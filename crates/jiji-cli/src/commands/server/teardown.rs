use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use jiji_config::{validate_config, ContainerEngine, NamedServer};
use jiji_network::NetworkPlanner;
use jiji_ssh::{SshPool, SshSession};
use jiji_tui::Ui;

use crate::audit::{self, AuditStatus};
use crate::lock::{LockRequest, LockScope};
use crate::teardown_plan::ServerTeardownPlan;
use crate::{
    agent_install, container_ops, env_resolution, image_teardown, network_teardown, proxy_teardown,
    ssh_adapter, teardown_plan, volume_teardown,
};

#[derive(Debug)]
enum TeardownStepResult {
    Removed,
    AlreadyAbsent,
    Retained { reason: String },
    Failed { error: String },
}

enum HostTeardownOutcome {
    Unreachable {
        error: String,
    },
    /// Dry run only: successfully discovered, but never executed.
    Planned,
    Completed {
        steps: Vec<(String, TeardownStepResult)>,
    },
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    environment: Option<&str>,
    config_file: Option<&str>,
    hosts: Option<&str>,
    services: Option<&str>,
    yes: bool,
    remove_volumes: bool,
    dry_run: bool,
) -> anyhow::Result<()> {
    Ui::section("Server Teardown:");
    let started_at = std::time::Instant::now();

    let start = std::env::current_dir()?;
    let config_path = config_file.map(std::path::Path::new);
    let (config, path) =
        crate::config_loading::load_config_for_ssh(environment, config_path, &start).await?;
    Ui::say(&format!("Configuration loaded from: {}", path.display()), 1);

    let validation = validate_config(&config);
    if !validation.valid {
        Ui::error(&format!(
            "Configuration validation failed with {} error(s):",
            validation.errors.len()
        ));
        for e in &validation.errors {
            Ui::say(&format!("{}: {}", e.path, e.message), 1);
        }
        anyhow::bail!("Configuration is invalid; fix the errors above and try again");
    }

    if services.is_some() {
        anyhow::bail!(
            "`jiji server teardown` does not accept -S/--services: host infrastructure cannot be partially torn down. Use -H/--hosts to select servers instead."
        );
    }

    let ssh = config.ssh.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "No `ssh:` section configured in {}. Add at least `ssh.user:` before running server teardown.",
            path.display()
        )
    })?;

    if config.servers.is_empty() {
        anyhow::bail!("No servers are configured in {}.", path.display());
    }

    // Unlike `network setup`, teardown must remove whatever was actually installed previously,
    // not reflect whether networking is currently enabled in config -- so the plan is always
    // built, even when `network.enabled` is false.
    let network_plan = NetworkPlanner::new()
        .plan(&config)
        .map_err(|error| anyhow::anyhow!("Could not build the private network plan: {error}"))?;

    let host_filters = split_comma_trimmed(hosts);
    let target_names: BTreeSet<String> = network_plan
        .select_hosts(&host_filters)?
        .into_iter()
        .map(|server| server.name.clone())
        .collect();

    let mut named_servers: Vec<(String, NamedServer)> = config
        .servers
        .iter()
        .filter(|(name, _)| target_names.contains(*name))
        .map(|(name, server)| (name.clone(), server.clone()))
        .collect();
    named_servers.sort_by(|a, b| a.0.cmp(&b.0));

    Ui::say(
        &format!(
            "Targeting {} server(s): {}",
            named_servers.len(),
            named_servers
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        1,
    );

    let engine = config.builder.engine;
    let project = config.project.clone();

    let pool = SshPool::new(ssh.max_concurrent_starts as usize);
    let mut connect_operations = Vec::with_capacity(named_servers.len());
    for (name, server) in &named_servers {
        connect_operations.push(ssh_adapter::connect_options(name, server, &ssh)?);
    }

    Ui::section("Connecting:");
    let operations: Vec<_> = connect_operations
        .into_iter()
        .map(|options| move || async move { SshSession::connect(&options).await })
        .collect();
    let connections = pool.execute_concurrent(operations).await;

    let mut sessions: BTreeMap<String, Arc<SshSession>> = BTreeMap::new();
    let mut outcomes: BTreeMap<String, HostTeardownOutcome> = BTreeMap::new();
    for ((name, server), connection) in named_servers.iter().zip(connections) {
        match connection {
            Ok(session) => {
                Ui::say(&format!("{name} ({}): connected", server.host), 1);
                sessions.insert(name.clone(), Arc::new(session));
            }
            Err(error) => {
                // Deliberately does not abort the whole run: one unreachable host must not hide
                // successful teardown work on the rest.
                Ui::error(&format!("{name} ({}): {error}", server.host));
                outcomes.insert(
                    name.clone(),
                    HostTeardownOutcome::Unreachable {
                        error: error.to_string(),
                    },
                );
            }
        }
    }

    Ui::section("Discovering:");
    let mut plans: BTreeMap<String, ServerTeardownPlan> = BTreeMap::new();
    for (name, session) in &sessions {
        match teardown_plan::discover(
            session,
            engine,
            &config,
            &network_plan.servers[name],
            remove_volumes,
        )
        .await
        {
            Ok(plan) => {
                for notice in teardown_plan::render_other_project_notices(
                    &plan.network.other_project_containers,
                ) {
                    Ui::warn(&format!("{name}: {notice}"));
                }
                Ui::say(&teardown_plan::render_summary(&plan), 1);
                plans.insert(name.clone(), plan);
            }
            Err(error) => {
                Ui::error(&format!(
                    "{name}: could not discover teardown plan: {error}"
                ));
                outcomes.insert(
                    name.clone(),
                    HostTeardownOutcome::Unreachable {
                        error: error.to_string(),
                    },
                );
            }
        }
    }

    if plans.is_empty() {
        close_all(&sessions).await;
        return print_summary_and_exit(&outcomes);
    }

    if dry_run {
        Ui::say("Dry run: no changes were made.", 1);
        for name in plans.keys() {
            outcomes.insert(name.clone(), HostTeardownOutcome::Planned);
        }
        close_all(&sessions).await;
        return print_summary_and_exit(&outcomes);
    }

    Ui::section("About to tear down:");
    if remove_volumes {
        Ui::warn("--volumes will permanently delete jiji-owned named volumes (application data) for the servers listed above.");
    }
    Ui::say(
        "Unrelated container engine resources (containers, images, volumes, networks not owned by jiji) will be retained.",
        1,
    );

    if !yes {
        let confirmed = Ui::confirm_typed(
            &format!("Type the project name \"{project}\" to continue"),
            &project,
        )?;
        if !confirmed {
            close_all(&sessions).await;
            anyhow::bail!("Teardown cancelled: project name did not match.");
        }
    }

    let lock_requests: Vec<LockRequest> = plans
        .keys()
        .map(|name| LockRequest::new(LockScope::HostRuntime, name.clone()))
        .collect();
    let teardown_result = crate::commands::lock::with_locks(
        &pool,
        &sessions,
        &project,
        lock_requests,
        format!(
            "jiji server teardown: {}",
            plans.keys().cloned().collect::<Vec<_>>().join(", ")
        ),
        crate::commands::lock::AutomaticLockOptions {
            timeout: 300,
            force: false,
        },
        || async {
            Ui::section("Tearing Down:");
            let hosts: Vec<String> = plans.keys().cloned().collect();
            let teardown_progress = jiji_tui::ServerSetupProgress::with_title(
                hosts.clone(),
                "Tearing down".to_string(),
            );
            let tp_handle = teardown_progress.handle();
            for (name, plan) in &plans {
                tp_handle.set_status(name, "tearing down");
                let session = sessions.get(name).expect("connected above");
                Ui::say(&format!("{name}:"), 1);
                let steps = execute_host_teardown(
                    session,
                    engine,
                    &network_plan,
                    name,
                    &project,
                    plan,
                    remove_volumes,
                    &config,
                )
                .await;
                for (resource, result) in &steps {
                    match result {
                        TeardownStepResult::Removed => Ui::say(&format!("{resource}: removed"), 2),
                        TeardownStepResult::AlreadyAbsent => {
                            Ui::say(&format!("{resource}: already absent"), 2)
                        }
                        TeardownStepResult::Retained { reason } => {
                            Ui::warn(&format!("  {resource}: retained ({reason})"))
                        }
                        TeardownStepResult::Failed { error } => {
                            Ui::error(&format!("  {resource}: failed ({error})"))
                        }
                    }
                }
                // Written after teardown, deliberately: teardown's own "project staging directory"
                // step (above) already `rm -rf`s `.jiji/{project}` -- the same directory audit entries
                // live under -- since it holds plaintext secrets. Recording here recreates that
                // directory containing nothing but this one entry, which is the intended outcome: a
                // forensic record that this project's remote state was torn down survives the teardown
                // that produced it, without resurrecting any of the secret-bearing scratch data it held.
                let failed = steps
                    .iter()
                    .any(|(_, result)| matches!(result, TeardownStepResult::Failed { .. }));
                audit::record(
                    session,
                    &project,
                    "server_teardown",
                    if failed {
                        AuditStatus::Failed
                    } else {
                        AuditStatus::Success
                    },
                    format!("{} step(s)", steps.len()),
                    Some(&LockScope::HostRuntime.to_string()),
                    None,
                    Some(started_at.elapsed()),
                )
                .await;
                if failed {
                    tp_handle.mark_failed(name, "teardown failed");
                } else {
                    let removed = steps
                        .iter()
                        .filter(|(_, r)| matches!(r, TeardownStepResult::Removed))
                        .count();
                    tp_handle.mark_success(name, &format!("{removed} removed"));
                }
                outcomes.insert(name.clone(), HostTeardownOutcome::Completed { steps });
            }
            teardown_progress.finish();

            print_summary_and_exit(&outcomes)
        },
    )
    .await;
    close_all(&sessions).await;
    teardown_result
}

/// Runs every teardown step for one host, in the order the approved plan specifies: proxy routes,
/// then application containers, then (optionally) volumes, then images, then the shared proxy
/// container, then the service VIP/NAT mappings, then the network layer. Never returns an error
/// itself -- every failure is captured as a `Failed` step so the rest of this host's teardown (and
/// every other host) can still proceed.
#[allow(clippy::too_many_arguments)]
async fn execute_host_teardown(
    session: &SshSession,
    engine: ContainerEngine,
    network_plan: &jiji_network::NetworkPlan,
    server_name: &str,
    project: &str,
    plan: &ServerTeardownPlan,
    remove_volumes: bool,
    config: &jiji_config::Config,
) -> Vec<(String, TeardownStepResult)> {
    let mut steps = Vec::new();

    // Stopped first, unconditionally, before any other step: the agent's own continuous
    // reconcile loop (local_reconcile.rs, driven by the proxy_routes/bridge/WireGuard state baked
    // into its mesh config at `server setup` time) reapplies exactly what this teardown is about
    // to remove -- proxy routes, jiji-proxy itself, the bridge, WireGuard -- on its own
    // `reconcile_interval_secs` tick, independent of and unaware of this SSH-driven teardown.
    // Confirmed live: with the agent removed later (originally last, then experimentally just
    // before jiji-proxy's own container step), it won available time to reapply a route this same
    // teardown had already reported removed moments earlier, and separately to recreate jiji-proxy
    // itself after its own container-removal step reported success. Stopping the agent before
    // touching anything it reconciles closes every variant of that race at once. Deliberately not
    // gated behind the later `application_layer_failed` check (its original placement's
    // rationale): the agent provides no interactive help investigating a stuck container removal,
    // it only fights every other step's changes, so there's no reason to keep it alive through a
    // failure either.
    match agent_install::remove_agent(session, project).await {
        Ok(was_present) => steps.push(("jiji agent".to_string(), present_or_absent(was_present))),
        Err(error) => steps.push((
            "jiji agent".to_string(),
            TeardownStepResult::Failed {
                error: error.to_string(),
            },
        )),
    }

    // Re-check live routes after removing the project agent and restarting the host agent so any
    // route re-applied between discovery and agent removal is also cleared.
    let mut proxy_routes = plan.proxy_routes.clone();
    let mut tcp_proxy_routes = plan.tcp_proxy_routes.clone();
    if let Ok((live_http, live_tcp)) = teardown_plan::discover_project_routes(
        session,
        engine,
        config,
        &network_plan.servers[server_name],
    )
    .await
    {
        for route in live_http {
            if !proxy_routes.contains(&route) {
                proxy_routes.push(route);
            }
        }
        for port in live_tcp {
            if !tcp_proxy_routes.contains(&port) {
                tcp_proxy_routes.push(port);
            }
        }
    }

    match proxy_teardown::remove_project_routes(session, engine, &proxy_routes, &proxy_routes).await
    {
        Ok(results) => {
            for ((host, path_prefix), removed) in results {
                steps.push((
                    format!(
                        "proxy route '{}'",
                        format_route(&host, path_prefix.as_deref())
                    ),
                    present_or_absent(removed),
                ));
            }
        }
        Err(error) => steps.push((
            "proxy routes".to_string(),
            TeardownStepResult::Failed {
                error: error.to_string(),
            },
        )),
    }

    match proxy_teardown::remove_project_tcp_routes(
        session,
        engine,
        &tcp_proxy_routes,
        &tcp_proxy_routes,
    )
    .await
    {
        Ok(results) => {
            for (listen_port, removed) in results {
                steps.push((
                    format!("tcp proxy route 'tcp:{listen_port}'"),
                    present_or_absent(removed),
                ));
            }
        }
        Err(error) => steps.push((
            "tcp proxy routes".to_string(),
            TeardownStepResult::Failed {
                error: error.to_string(),
            },
        )),
    }

    let mut application_layer_failed = false;
    for container in order_containers_for_removal(&plan.containers, config) {
        if let Err(error) = container_ops::stop_if_running(session, engine, &container.name).await {
            steps.push((
                format!("container '{}'", container.name),
                TeardownStepResult::Failed {
                    error: error.to_string(),
                },
            ));
            application_layer_failed = true;
            continue;
        }
        match container_ops::remove_if_present(session, engine, &container.name).await {
            Ok(removed) => steps.push((
                format!("container '{}'", container.name),
                present_or_absent(removed),
            )),
            Err(error) => {
                steps.push((
                    format!("container '{}'", container.name),
                    TeardownStepResult::Failed {
                        error: error.to_string(),
                    },
                ));
                application_layer_failed = true;
            }
        }
    }

    if remove_volumes {
        match volume_teardown::remove(session, engine, &plan.volumes).await {
            Ok(results) => {
                for (name, removed) in results {
                    let matching = plan.volumes.iter().find(|volume| volume.name == name);
                    let service = matching.map_or("unknown", |volume| volume.service.as_str());
                    let result = if removed {
                        TeardownStepResult::Removed
                    } else {
                        match matching.and_then(|volume| volume.blocked_by.clone()) {
                            Some(reason) => TeardownStepResult::Retained { reason },
                            None => TeardownStepResult::AlreadyAbsent,
                        }
                    };
                    steps.push((format!("volume '{name}' (service '{service}')"), result));
                }
            }
            Err(error) => steps.push((
                "volumes".to_string(),
                TeardownStepResult::Failed {
                    error: error.to_string(),
                },
            )),
        }
    }

    // Image removal correctness depends on this project's containers already being gone (so
    // "referenced elsewhere" only ever means a genuinely unrelated container); skip it if that
    // didn't fully succeed rather than risk removing an image a still-running container needs.
    if !application_layer_failed {
        match image_teardown::discover_and_remove(session, engine, &plan.images).await {
            Ok(results) => {
                for (image, outcome) in results {
                    let result = match outcome {
                        image_teardown::ImageOutcome::Removed => TeardownStepResult::Removed,
                        image_teardown::ImageOutcome::NotPresent => {
                            TeardownStepResult::AlreadyAbsent
                        }
                        image_teardown::ImageOutcome::RetainedInUseBy(names) => {
                            TeardownStepResult::Retained {
                                reason: format!("still used by {}", names.join(", ")),
                            }
                        }
                    };
                    steps.push((format!("image '{image}'"), result));
                }
            }
            Err(error) => steps.push((
                "images".to_string(),
                TeardownStepResult::Failed {
                    error: error.to_string(),
                },
            )),
        }
    }

    // The staged env-file/mount-upload tree (env_resolution::project_staging_dir) is
    // deploy-generated scratch data, not user-facing persistent storage -- it includes resolved
    // secrets in plaintext, so it's removed by default rather than gated behind --volumes.
    if plan.project_directory_exists {
        let path = env_resolution::project_staging_dir(project);
        let command = format!("rm -rf {path}");
        match session.execute(&command).await {
            Ok(result) if result.success => steps.push((
                "project staging directory".to_string(),
                TeardownStepResult::Removed,
            )),
            Ok(result) => steps.push((
                "project staging directory".to_string(),
                TeardownStepResult::Failed {
                    error: result.stderr.trim().to_string(),
                },
            )),
            Err(error) => steps.push((
                "project staging directory".to_string(),
                TeardownStepResult::Failed {
                    error: error.to_string(),
                },
            )),
        }
    } else {
        steps.push((
            "project staging directory".to_string(),
            TeardownStepResult::AlreadyAbsent,
        ));
    }

    match proxy_teardown::teardown_proxy_container_if_unused(session, engine, project).await {
        Ok(proxy_teardown::ProxyContainerOutcome::Removed) => {
            steps.push((
                "jiji-proxy container".to_string(),
                TeardownStepResult::Removed,
            ));
        }
        Ok(proxy_teardown::ProxyContainerOutcome::AlreadyAbsent) => {
            steps.push((
                "jiji-proxy container".to_string(),
                TeardownStepResult::AlreadyAbsent,
            ));
        }
        Ok(proxy_teardown::ProxyContainerOutcome::RetainedInUseBy(routes, tcp_routes)) => {
            let mut rendered: Vec<String> = routes
                .iter()
                .map(|route| format_route(&route.host, route.path_prefix.as_deref()))
                .collect();
            rendered.extend(
                tcp_routes
                    .iter()
                    .map(|route| format!("tcp:{}", route.listen_port)),
            );
            steps.push((
                "jiji-proxy container".to_string(),
                TeardownStepResult::Retained {
                    reason: format!("still serving route(s): {}", rendered.join(", ")),
                },
            ));
        }
        Ok(proxy_teardown::ProxyContainerOutcome::RetainedForAgents(units)) => {
            steps.push((
                "jiji-proxy container".to_string(),
                TeardownStepResult::Retained {
                    reason: format!(
                        "shared with other projects on this host: {}. If one no longer uses it, run `jiji server teardown` from that project",
                        units.join(", ")
                    ),
                },
            ));
        }
        Err(error) => {
            steps.push((
                "jiji-proxy container".to_string(),
                TeardownStepResult::Failed {
                    error: error.to_string(),
                },
            ));
        }
    }

    // jiji-proxy may still be running for other projects (it's shared/multi-homed, see
    // `crate::proxy`'s notes), in which case the step above retained it rather than removing it
    // -- either way, it must be disconnected from *this* project's bridge specifically before the
    // bridge itself can be removed. Tolerant of jiji-proxy being absent or already disconnected.
    let bridge_name = jiji_network::bridge_network_name(project);
    match crate::proxy::disconnect_bridge_if_attached(session, engine, &bridge_name).await {
        Ok(was_attached) => {
            steps.push((
                "jiji-proxy network attachment".to_string(),
                present_or_absent(was_attached),
            ));
            let ingress_result =
                match crate::proxy::parse_public_host(&network_plan.servers[server_name]) {
                    Ok(public_host) => {
                        crate::proxy_ingress::refresh_from_surviving_attachment(
                            session,
                            engine,
                            public_host,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                };
            match ingress_result {
                Ok(_) => {}
                Err(error) => steps.push((
                    "jiji-proxy ingress rule".to_string(),
                    TeardownStepResult::Failed {
                        error: error.to_string(),
                    },
                )),
            }
        }
        Err(error) => steps.push((
            "jiji-proxy network attachment".to_string(),
            TeardownStepResult::Failed {
                error: error.to_string(),
            },
        )),
    }

    // Application removal must precede network removal, and a failed application-layer step must
    // not silently continue into destroying network infrastructure a still-running container (or
    // one we couldn't confirm was removed) still depends on.
    if application_layer_failed {
        steps.push((
            "network layer".to_string(),
            TeardownStepResult::Retained {
                reason: "skipped because application-layer teardown had failures".to_string(),
            },
        ));
        return steps;
    }

    if let Err(error) = network_teardown::stop_and_disable_units(session, engine, project).await {
        steps.push((
            "network systemd units".to_string(),
            TeardownStepResult::Failed {
                error: error.to_string(),
            },
        ));
    } else {
        steps.push((
            "network systemd units".to_string(),
            TeardownStepResult::Removed,
        ));
    }

    if let Err(error) = network_teardown::remove_wireguard(session, project).await {
        steps.push((
            "wireguard configuration".to_string(),
            TeardownStepResult::Failed {
                error: error.to_string(),
            },
        ));
    } else {
        steps.push((
            "wireguard configuration".to_string(),
            TeardownStepResult::Removed,
        ));
    }

    if let Err(error) = network_teardown::remove_nftables(session, project).await {
        steps.push((
            "service-nat nftables table".to_string(),
            TeardownStepResult::Failed {
                error: error.to_string(),
            },
        ));
    } else {
        steps.push((
            "service-nat nftables table".to_string(),
            TeardownStepResult::Removed,
        ));
    }

    let tcp_tables_step = "jiji-proxy TCP route tables".to_string();
    match crate::proxy_ingress::remove_project_tcp_tables(session, engine, project).await {
        Ok(()) => steps.push((tcp_tables_step, TeardownStepResult::Removed)),
        Err(error) => steps.push((
            tcp_tables_step,
            TeardownStepResult::Failed {
                error: error.to_string(),
            },
        )),
    }

    match network_teardown::remove_bridge_and_engine_network(session, engine, project).await {
        Ok(network_teardown::NetworkRemovalOutcome::Removed) => steps.push((
            "jiji bridge network".to_string(),
            TeardownStepResult::Removed,
        )),
        Ok(network_teardown::NetworkRemovalOutcome::AlreadyAbsent) => steps.push((
            "jiji bridge network".to_string(),
            TeardownStepResult::AlreadyAbsent,
        )),
        Ok(network_teardown::NetworkRemovalOutcome::RetainedAttached(count)) => steps.push((
            "jiji bridge network".to_string(),
            TeardownStepResult::Retained {
                reason: format!("{count} container(s) still attached"),
            },
        )),
        Err(error) => steps.push((
            "jiji bridge network".to_string(),
            TeardownStepResult::Failed {
                error: error.to_string(),
            },
        )),
    }

    if let Err(error) = network_teardown::remove_compiled_state(session, project).await {
        steps.push((
            "compiled network state".to_string(),
            TeardownStepResult::Failed {
                error: error.to_string(),
            },
        ));
    } else {
        steps.push((
            "compiled network state".to_string(),
            TeardownStepResult::Removed,
        ));
    }

    steps
}

/// A `network_mode: service:<upstream>` dependent shares its upstream's container network
/// namespace (`--network container:<id>`), so the engine refuses to remove the upstream's
/// container while the dependent's still exists ("has dependent containers which must be
/// removed before it", confirmed live on Podman) -- stopping the upstream first would also sever
/// the dependent's own network stack. Stable-partitions containers into dependents first, then
/// everything else, so a dependent is always stopped/removed before the upstream it shares a
/// namespace with. Config only supports one level of chaining (an upstream can't itself be a
/// dependent), so a single partition pass is sufficient -- no dependent can depend on another
/// dependent.
fn order_containers_for_removal<'a>(
    containers: &'a [container_ops::ContainerSummary],
    config: &jiji_config::Config,
) -> Vec<&'a container_ops::ContainerSummary> {
    let is_dependent = |container: &container_ops::ContainerSummary| -> bool {
        container
            .service
            .as_ref()
            .and_then(|service_name| config.services.get(service_name))
            .is_some_and(|service| service.network_mode_dependency().is_some())
    };
    let (mut dependents, mut rest): (Vec<_>, Vec<_>) = containers
        .iter()
        .partition(|container| is_dependent(container));
    dependents.append(&mut rest);
    dependents
}

fn present_or_absent(was_present: bool) -> TeardownStepResult {
    if was_present {
        TeardownStepResult::Removed
    } else {
        TeardownStepResult::AlreadyAbsent
    }
}

/// A route's identity for display: its host, plus the path prefix if it's not the catch-all.
fn format_route(host: &str, path_prefix: Option<&str>) -> String {
    match path_prefix {
        Some(prefix) => format!("{host}{prefix}"),
        None => host.to_string(),
    }
}

/// Prints the final per-host bucket and returns a non-zero exit (via `Err`) if any host wasn't
/// fully torn down. A `Retained` step is a safe, sometimes-expected outcome (e.g. a shared
/// jiji-proxy still serving another project) and never counts as a failure by itself; only
/// `Failed` steps and unreachable hosts do.
fn print_summary_and_exit(outcomes: &BTreeMap<String, HostTeardownOutcome>) -> anyhow::Result<()> {
    Ui::section("Teardown Summary:");
    let mut failures = 0usize;
    for (name, outcome) in outcomes {
        match outcome {
            HostTeardownOutcome::Unreachable { error } => {
                Ui::error(&format!("{name}: unreachable ({error})"));
                failures += 1;
            }
            HostTeardownOutcome::Planned => {
                Ui::say(&format!("{name}: plan ready (dry run, nothing changed)"), 1);
            }
            HostTeardownOutcome::Completed { steps } => {
                let failed = steps
                    .iter()
                    .filter(|(_, result)| matches!(result, TeardownStepResult::Failed { .. }))
                    .count();
                if failed > 0 {
                    Ui::error(&format!(
                        "{name}: partially torn down ({failed} step(s) failed)"
                    ));
                    failures += 1;
                } else {
                    Ui::success(&format!("{name}: fully torn down"));
                }
            }
        }
    }
    if failures > 0 {
        anyhow::bail!("Teardown incomplete for {failures} server(s); see the summary above.");
    }
    Ok(())
}

fn split_comma_trimmed(value: Option<&str>) -> Vec<String> {
    value
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

async fn close_all(sessions: &BTreeMap<String, Arc<SshSession>>) {
    for session in sessions.values() {
        session.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use container_ops::ContainerSummary;

    fn config(yaml: &str) -> jiji_config::Config {
        serde_yaml::from_str(yaml).unwrap()
    }

    fn container(name: &str, service: &str) -> ContainerSummary {
        ContainerSummary {
            name: name.to_string(),
            project: Some("demo".to_string()),
            service: Some(service.to_string()),
            server: Some("app".to_string()),
            status: "running".to_string(),
        }
    }

    #[test]
    fn dependent_container_is_ordered_before_its_upstream() {
        let config = config(
            "project: demo\nbuilder: { engine: docker }\nservers: {}\nservices:\n  gluetun:\n    image: qmcgaw/gluetun\n  qbittorrent:\n    image: linuxserver/qbittorrent\n    network_mode: service:gluetun\n",
        );
        // Discovery order matches the engine's own listing, which has no relationship to the
        // dependency graph -- the upstream ('gluetun') is listed first here on purpose, to prove
        // the ordering function is what fixes it, not incidental discovery order.
        let containers = vec![
            container("demo-gluetun-abc123456789", "gluetun"),
            container("demo-qbittorrent-def123456789", "qbittorrent"),
        ];
        let ordered = order_containers_for_removal(&containers, &config);
        assert_eq!(
            ordered.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["demo-qbittorrent-def123456789", "demo-gluetun-abc123456789"]
        );
    }

    #[test]
    fn containers_without_a_dependency_relationship_keep_their_relative_order() {
        let config = config(
            "project: demo\nbuilder: { engine: docker }\nservers: {}\nservices:\n  web:\n    image: example/web\n  worker:\n    image: example/worker\n",
        );
        let containers = vec![
            container("demo-web-abc123456789", "web"),
            container("demo-worker-def123456789", "worker"),
        ];
        let ordered = order_containers_for_removal(&containers, &config);
        assert_eq!(
            ordered.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["demo-web-abc123456789", "demo-worker-def123456789"]
        );
    }

    #[test]
    fn a_container_whose_service_no_longer_exists_in_config_is_treated_as_non_dependent() {
        // Discovery finds containers by label, independent of current config (see
        // `list_managed_containers`'s own doc comment) -- a service since removed from config must
        // not panic or be misclassified here.
        let config =
            config("project: demo\nbuilder: { engine: docker }\nservers: {}\nservices: {}\n");
        let containers = vec![container("demo-stale-abc123456789", "removed-service")];
        let ordered = order_containers_for_removal(&containers, &config);
        assert_eq!(ordered.len(), 1);
    }
}
