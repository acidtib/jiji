//! `jiji server upgrade`: reads each selected host's actual `jiji-agent`/`jiji-proxy` versions,
//! compares them against what this CLI was built against, and upgrades only what's outdated --
//! collapsing the manual `jiji server setup` + `jiji proxy restart` + `jiji network diagnostics`
//! sequence into one command. Reuses `server setup`'s own
//! enrollment machinery (`gather_membership_view`/`enroll_agent_targets`) and `agent_install`/
//! `proxy`'s existing idempotent install primitives; introduces no new agent/proxy RPC.

use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;
use std::sync::Arc;
use std::time::Instant;

use jiji_agent::api::{RequestBody, ResponseBody};
use jiji_agent::host_install::InstallReport;
use jiji_agent::membership::MembershipScope;
use jiji_config::{validate_config, Config, ContainerEngine, NamedServer};
use jiji_network::NetworkPlanner;
use jiji_ssh::{SshPool, SshSession};
use jiji_tui::Ui;

use crate::agent_distribution::{self, AgentBinarySource};
use crate::agent_install;
use crate::audit::{self, AuditStatus};
use crate::co_resident;
use crate::commands::deploy::split_comma_trimmed;
use crate::commands::server::setup::{
    connect_for_setup, enroll_agent_targets, gather_membership_view,
};
use crate::engine;
use crate::lock::{LockRequest, LockScope};
use crate::ssh_adapter;

type ComponentOutcomes = BTreeMap<String, Result<String, String>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionStatus {
    Current,
    Outdated,
    Ahead,
    Unknown,
    /// The host could not be reached at all.
    Unavailable,
    /// The host is reachable but the component did not answer its version read.
    NotResponding,
}

impl VersionStatus {
    fn label(self) -> &'static str {
        match self {
            VersionStatus::Current => "current",
            VersionStatus::Outdated => "outdated",
            VersionStatus::Ahead => "ahead",
            VersionStatus::Unknown => "unknown",
            VersionStatus::Unavailable => "unavailable",
            VersionStatus::NotResponding => "not responding",
        }
    }
}

/// `found < required` -> `Outdated`, `found > required` -> `Ahead`, equal -> `Current`; either
/// string failing to parse -> `Unknown` (fails open, same posture as
/// `version_requirements::check_min_version`). Never returns `Unavailable`/`NotResponding`: those
/// are decided by the read step itself (connection/command failure), not by this pure comparison.
fn compare_versions(found: &str, required: &str) -> VersionStatus {
    match (
        engine::parse_version(found),
        engine::parse_version(required),
    ) {
        (Some(found), Some(required)) if found < required => VersionStatus::Outdated,
        (Some(found), Some(required)) if found > required => VersionStatus::Ahead,
        (Some(_), Some(_)) => VersionStatus::Current,
        _ => VersionStatus::Unknown,
    }
}

#[derive(Clone)]
struct ComponentRead {
    found: Option<String>,
    status: VersionStatus,
}

fn classify(read: Result<String, String>, required: &str) -> ComponentRead {
    match read {
        Ok(version) => {
            let status = compare_versions(&version, required);
            ComponentRead {
                found: Some(version),
                status,
            }
        }
        Err(_) => ComponentRead {
            found: None,
            status: VersionStatus::NotResponding,
        },
    }
}

struct HostRead {
    agent: ComponentRead,
    proxy: ComponentRead,
    host_agent: Option<crate::host_agent::HostAgentInfo>,
}

fn host_agent_is_current(info: Option<&crate::host_agent::HostAgentInfo>) -> bool {
    let Some(info) = info else {
        return false;
    };
    if !info.active {
        return false;
    }
    let Some(version) = info.version.as_deref() else {
        return false;
    };
    matches!(
        classify(
            Ok(version.to_string()),
            crate::version_requirements::AGENT_BUILD_VERSION
        )
        .status,
        VersionStatus::Current | VersionStatus::Ahead
    )
}

async fn read_agent_version(session: &SshSession, project: &str) -> Result<String, String> {
    match crate::agent_client::call(session, project, None, RequestBody::Health).await {
        Ok(ResponseBody::Health { version, .. }) => Ok(version),
        Ok(other) => Err(format!("agent returned an unexpected response: {other:?}")),
        Err(error) => Err(error.to_string()),
    }
}

async fn read_proxy_version(
    session: &SshSession,
    engine: ContainerEngine,
) -> Result<String, String> {
    let command = crate::proxy_routes::render_version_command(engine);
    match session.execute(&command).await {
        Ok(result) if result.success => Ok(result.stdout.trim().to_string()),
        Ok(result) => Err(result.stderr.trim().to_string()),
        Err(error) => Err(error.to_string()),
    }
}

fn describe_found(read: &ComponentRead) -> String {
    match &read.found {
        Some(version) => format!("v{version}"),
        None => read.status.label().to_string(),
    }
}

pub async fn run(
    environment: Option<&str>,
    config_file: Option<&str>,
    hosts: Option<&str>,
    services: Option<&str>,
    yes: bool,
) -> anyhow::Result<()> {
    Ui::section("Server Upgrade:");
    let started_at = Instant::now();

    if services.is_some() {
        anyhow::bail!(
            "`jiji server upgrade` does not accept -S/--services: it upgrades host-level components shared across every service, not per-service state. Use -H/--hosts to select servers instead."
        );
    }

    let start = std::env::current_dir()?;
    let config_path = config_file.map(std::path::Path::new);
    let (config, path) =
        crate::config_loading::load_config_for_routes(environment, config_path, &start, None)
            .await?;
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

    let ssh = config.ssh.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "No `ssh:` section configured in {}. Add at least `ssh.user:` before running server upgrade.",
            path.display()
        )
    })?;

    if config.servers.is_empty() {
        anyhow::bail!("No servers are configured in {}.", path.display());
    }

    let network_plan = NetworkPlanner::new()
        .plan(&config)
        .map_err(|error| anyhow::anyhow!("Could not build the private network plan: {error}"))?;

    let host_filters = split_comma_trimmed(hosts);
    let target_names: BTreeSet<String> = network_plan
        .select_hosts(&host_filters)?
        .into_iter()
        .map(|server| server.name.clone())
        .collect();

    let mut servers: Vec<(String, NamedServer)> = config
        .servers
        .iter()
        .filter(|(name, _)| target_names.contains(*name))
        .map(|(name, server)| (name.clone(), server.clone()))
        .collect();
    servers.sort_by(|a, b| a.0.cmp(&b.0));

    Ui::say(
        &format!(
            "Targeting {} server(s): {}",
            servers.len(),
            servers
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        1,
    );

    Ui::section("Connecting:");
    let pool = SshPool::new(ssh.max_concurrent_starts as usize);
    let mut connect_operations = Vec::with_capacity(servers.len());
    for (name, server) in &servers {
        connect_operations.push(ssh_adapter::connect_options(name, server, &ssh)?);
    }
    let operations: Vec<_> = connect_operations
        .into_iter()
        .map(|options| move || async move { connect_for_setup(&options).await })
        .collect();
    let connections = pool.execute_concurrent(operations).await;

    let mut sessions: BTreeMap<String, Arc<SshSession>> = BTreeMap::new();
    let mut reads: BTreeMap<String, HostRead> = BTreeMap::new();
    for ((name, server), connection) in servers.iter().zip(connections) {
        match connection {
            Ok(session) => {
                Ui::say(&format!("{name} ({}): connected", server.host), 1);
                sessions.insert(name.clone(), Arc::new(session));
            }
            Err(error) => {
                Ui::error(&format!("{name} ({}): {error}", server.host));
                reads.insert(
                    name.clone(),
                    HostRead {
                        agent: ComponentRead {
                            found: None,
                            status: VersionStatus::Unavailable,
                        },
                        proxy: ComponentRead {
                            found: None,
                            status: VersionStatus::Unavailable,
                        },
                        host_agent: None,
                    },
                );
            }
        }
    }
    if sessions.is_empty() {
        anyhow::bail!("Could not connect to any server; see the errors above");
    }

    let reachable: Vec<(String, NamedServer)> = servers
        .iter()
        .filter(|(name, _)| sessions.contains_key(name))
        .cloned()
        .collect();

    let lock_requests: Vec<LockRequest> = reachable
        .iter()
        .map(|(name, _)| LockRequest::new(LockScope::HostRuntime, name.clone()))
        .collect();

    Ui::section("Acquiring Locks:");
    let owned_locks = crate::lock::OwnedDeploymentLocks::acquire(
        &pool,
        &sessions,
        &config.project,
        lock_requests,
        format!(
            "jiji server upgrade: {}",
            reachable
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        300,
        false,
    )
    .await?;
    Ui::say(&format!("Acquired {} lock(s).", reachable.len()), 1);

    let upgrade_result: anyhow::Result<(ComponentOutcomes, ComponentOutcomes, Vec<String>)> = async {
        Ui::section("Reading Component Versions:");
        // Fan the per-host reads out over the session pool rather than awaiting each host's
        // two SSH round-trips in sequence: every session is already open and independent, so
        // this is pure latency saved, and the pool's own concurrency cap keeps the fan-out
        // under `max_concurrent_starts` for rate-limited SSH firewalls.
        let read_operations: Vec<_> = reachable
            .iter()
            .map(|(name, _)| {
                let session = Arc::clone(sessions.get(name).expect("connected above"));
                let project = config.project.clone();
                let engine = config.builder.engine;
                let name = name.clone();
                move || {
                    let session = Arc::clone(&session);
                    let project = project.clone();
                    let name = name.clone();
                    async move {
                        let agent = classify(
                            read_agent_version(&session, &project).await,
                            crate::version_requirements::AGENT_BUILD_VERSION,
                        );
                        let proxy = classify(
                            read_proxy_version(&session, engine).await,
                            jiji_network::PROXY_VERSION,
                        );
                        let host_agent = crate::host_agent::inspect(&session).await.ok().flatten();
                        let neighbors = co_resident::inspect(&session, &project).await;
                        (name, agent, proxy, host_agent, neighbors)
                    }
                }
            })
            .collect();
        let mut neighbor_warnings: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut co_resident_upgrades: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, agent, proxy, host_agent, neighbors) in
            pool.execute_concurrent(read_operations).await
        {
            match neighbors {
                Ok(neighbors) => {
                    let (older, current): (Vec<_>, Vec<_>) = neighbors
                        .into_iter()
                        .partition(co_resident::CoResidentAgent::older_than_this_cli);
                    if matches!(agent.status, VersionStatus::Ahead) {
                        let mut warnings = co_resident::warnings(&current);
                        for old in &older {
                            warnings.push(format!(
                                "{} is older, but this host runs a newer jiji-agent ({}); upgrade this host with a newer jiji CLI.",
                                old.describe(),
                                describe_found(&agent)
                            ));
                        }
                        neighbor_warnings.insert(name.clone(), warnings);
                    } else {
                        co_resident_upgrades.insert(
                            name.clone(),
                            older.iter().map(|agent| agent.describe()).collect(),
                        );
                        neighbor_warnings.insert(name.clone(), co_resident::warnings(&current));
                    }
                }
                Err(error) => {
                    neighbor_warnings.insert(
                        name.clone(),
                        vec![format!("could not check other projects' agents: {error}")],
                    );
                }
            }
            Ui::say(
                &format!(
                    "{name}: jiji-agent {} ({}), jiji-proxy {} ({})",
                    describe_found(&agent),
                    agent.status.label(),
                    describe_found(&proxy),
                    proxy.status.label()
                ),
                1,
            );
            reads.insert(
                name,
                HostRead {
                    agent,
                    proxy,
                    host_agent,
                },
            );
        }

        Ui::section("Plan:");
        let mut any_outdated = false;
        let mut hosts_needing_install: BTreeSet<String> = BTreeSet::new();
        for (name, read) in &reads {
            let host_current = host_agent_is_current(read.host_agent.as_ref());
            let needs_upgrade = matches!(
                read.agent.status,
                VersionStatus::Outdated | VersionStatus::NotResponding
            ) || matches!(
                read.proxy.status,
                VersionStatus::Outdated | VersionStatus::NotResponding
            ) || co_resident_upgrades
                .get(name)
                .is_some_and(|agents| !agents.is_empty())
                || (!matches!(
                    read.agent.status,
                    VersionStatus::Unavailable | VersionStatus::Ahead
                ) && !host_current);
            if needs_upgrade {
                any_outdated = true;
                if !matches!(
                    read.agent.status,
                    VersionStatus::Unavailable | VersionStatus::Ahead
                ) {
                    hosts_needing_install.insert(name.clone());
                }
            }
            Ui::say(&format!("{name}:"), 1);
            Ui::say(
                &format!(
                    "jiji-agent: {} -> required v{} [{}]",
                    describe_found(&read.agent),
                    crate::version_requirements::AGENT_BUILD_VERSION,
                    plan_action(read.agent.status, true)
                ),
                2,
            );
            Ui::say(
                &format!(
                    "jiji-proxy: {} -> required v{} [{}]",
                    describe_found(&read.proxy),
                    jiji_network::PROXY_VERSION,
                    plan_action(read.proxy.status, false)
                ),
                2,
            );
            if !matches!(
                read.agent.status,
                VersionStatus::Unavailable | VersionStatus::Ahead
            ) && !host_current
            {
                let (found, action) = match &read.host_agent {
                    None => ("not installed".to_string(), "install"),
                    Some(info) if !info.active => ("not running".to_string(), "repair"),
                    Some(info) => (
                        info.version
                            .as_deref()
                            .map_or_else(|| "unknown".to_string(), |v| format!("v{v}")),
                        "upgrade",
                    ),
                };
                Ui::say(
                    &format!(
                        "jiji-host-agent: {found} -> required v{} [{action}]",
                        crate::version_requirements::AGENT_BUILD_VERSION
                    ),
                    2,
                );
            }
            for agent in co_resident_upgrades.get(name).into_iter().flatten() {
                Ui::say(
                    &format!(
                        "{agent} -> v{} [upgrade, other project on this host]",
                        crate::version_requirements::AGENT_BUILD_VERSION
                    ),
                    2,
                );
            }
            for warning in neighbor_warnings.get(name).into_iter().flatten() {
                Ui::result_warn(name, warning);
            }
        }

        if !any_outdated {
            Ui::say(
                "Nothing is outdated. Refreshing configuration on already-current hosts.",
                1,
            );
        } else if !yes {
            if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
                anyhow::bail!(
                    "Refusing to prompt for confirmation without a terminal attached. Pass --yes to confirm the upgrade when running non-interactively (e.g. CI/CD)."
                );
            }
            let confirmed = Ui::confirm("Proceed with upgrading these components?", true)?;
            if !confirmed {
                anyhow::bail!("Server upgrade cancelled: not confirmed.");
            }
        }

        // `Ahead` is excluded here, not just inside `upgrade_agents`: it must never be touched at
        // all (`docs`'s "ahead of required -> never touched, reported as such"), and
        // `ensure_agent` unconditionally stops the unit / rewrites its config / re-imports
        // membership regardless of `binary_path`, so the only way to honor that is to keep an
        // ahead-of-required host out of `upgrade_agents`'s target list entirely. A
        // `NotResponding` agent is a target: reinstalling and restarting it is the repair.
        let agent_reads: BTreeMap<String, ComponentRead> = reads
            .iter()
            .filter(|(_, read)| {
                !matches!(
                    read.agent.status,
                    VersionStatus::Unavailable | VersionStatus::Ahead
                )
            })
            .map(|(name, read)| (name.clone(), read.agent.clone()))
            .collect();

        Ui::section("Upgrading Hosts:");
        let (mut reports, host_errors) = if hosts_needing_install.is_empty() {
            (BTreeMap::new(), BTreeMap::new())
        } else {
            let binary_source = agent_distribution::resolve_agent_binary_source(
                "jiji server upgrade requires the authoritative jiji agent",
                |version| {
                    format!(
                        "No local jiji-agent binary found; installing jiji-agent v{version} from the \
                         release on hosts that need it."
                    )
                },
            )
            .await?;
            let install_targets: BTreeMap<String, ComponentRead> = agent_reads
                .iter()
                .filter(|(name, _)| hosts_needing_install.contains(*name))
                .map(|(name, read)| (name.clone(), read.clone()))
                .collect();
            upgrade_hosts(&config, &install_targets, &sessions, &binary_source).await
        };
        // Already-current hosts skip `host_agent::install` (avoiding a GitHub fetch and host
        // agent restart on a config-only refresh), but still receive config/membership refresh
        // unless an earlier host failed.
        if host_errors.is_empty() {
            for name in agent_reads.keys() {
                if !reports.contains_key(name) {
                    let version = reads
                        .get(name)
                        .and_then(|read| read.host_agent.as_ref())
                        .and_then(|info| info.version.clone())
                        .unwrap_or_else(|| {
                            crate::version_requirements::AGENT_BUILD_VERSION.to_string()
                        });
                    Ui::result_ok(name, &format!("host agent v{version} (already current)"));
                    reports.insert(
                        name.clone(),
                        InstallReport {
                            version,
                            upgraded: Vec::new(),
                            warnings: Vec::new(),
                            kept_newer: false,
                        },
                    );
                }
            }
        }
        let agent_targets: Vec<(String, NamedServer)> = reachable
            .iter()
            .filter(|(name, _)| reports.contains_key(name))
            .cloned()
            .collect();
        let ahead_names: BTreeSet<String> = reads
            .iter()
            .filter(|(_, read)| matches!(read.agent.status, VersionStatus::Ahead))
            .map(|(name, _)| name.clone())
            .collect();

        Ui::section("Upgrading Jiji Agent:");
        let (mut host_agent_outcomes, membership_problems) = if agent_targets.is_empty() {
            (BTreeMap::new(), Vec::new())
        } else {
            upgrade_agents(
                &config,
                &path,
                &network_plan,
                &agent_targets,
                &ssh,
                &sessions,
                &agent_reads,
                &reports,
                &ahead_names,
            )
            .await?
        };
        // Over anything recorded since: a host that failed above was not upgraded.
        for (name, error) in &host_errors {
            host_agent_outcomes.insert(name.clone(), Err(error.clone()));
        }
        for (name, read) in reads
            .iter()
            .filter(|(_, read)| matches!(read.agent.status, VersionStatus::Ahead))
        {
            // `entry`/`or_insert_with`, not a plain `insert`: `upgrade_agents` may already have
            // recorded a real outcome for this host (e.g. a membership-push failure through its
            // still-open lock session) that this friendly "not touched" default must never
            // silently overwrite.
            host_agent_outcomes.entry(name.clone()).or_insert_with(|| {
                Ok(format!(
                    "is ahead of required v{} (found {}); not touched",
                    crate::version_requirements::AGENT_BUILD_VERSION,
                    describe_found(&read.agent)
                ))
            });
        }
        for (name, outcome) in &host_agent_outcomes {
            match outcome {
                Ok(detail) => Ui::result_ok(name, &format!("jiji-agent {detail}")),
                Err(error) => Ui::result_error(name, &format!("jiji-agent: {error}")),
            }
        }

        Ui::section("Upgrading Jiji Proxy:");
        let host_proxy_outcomes = check_proxies(&config, &reads, &reports, &sessions).await;
        for (name, outcome) in &host_proxy_outcomes {
            match outcome {
                Ok(detail) => Ui::result_ok(name, &format!("jiji-proxy {detail}")),
                Err(error) => Ui::result_error(name, &format!("jiji-proxy: {error}")),
            }
        }

        for (name, session) in &sessions {
            audit_component(
                session,
                &config.project,
                started_at,
                "jiji-agent",
                reads[name].agent.status,
                host_agent_outcomes.get(name),
            )
            .await;
            audit_component(
                session,
                &config.project,
                started_at,
                "jiji-proxy",
                reads[name].proxy.status,
                host_proxy_outcomes.get(name),
            )
            .await;
        }

        Ok((host_agent_outcomes, host_proxy_outcomes, membership_problems))
    }
    .await;

    Ui::section("Releasing Locks:");
    let release_result = owned_locks.release(&pool, &sessions).await;
    for session in sessions.values() {
        session.close().await;
    }
    let (agent_outcomes, proxy_outcomes, membership_problems) =
        match (upgrade_result, release_result) {
            (Ok(outcomes), Ok(())) => outcomes,
            (Err(error), Ok(())) => return Err(error),
            (Ok(_), Err(release_error)) => return Err(release_error),
            (Err(error), Err(release_error)) => {
                return Err(error.context(format!("Additionally, {release_error}")))
            }
        };

    Ui::section("Summary:");
    // A mesh-wide membership push failure isn't tied to any one host's agent/proxy status, so it
    // can't be folded into the per-host loop below -- but it still means the mesh is left
    // desynchronized, so it must still fail the command the same way `jiji server setup` fails on
    // the identical underlying failure, instead of only ever warning about it.
    let mut failed = !membership_problems.is_empty();
    for (name, read) in &reads {
        if matches!(read.agent.status, VersionStatus::Unavailable) {
            failed = true;
        }
        if matches!(
            read.proxy.status,
            VersionStatus::Unavailable | VersionStatus::NotResponding
        ) && !matches!(proxy_outcomes.get(name), Some(Ok(_)))
        {
            failed = true;
        }
        if matches!(read.agent.status, VersionStatus::NotResponding)
            && !matches!(agent_outcomes.get(name), Some(Ok(_)))
        {
            failed = true;
        }
        if matches!(agent_outcomes.get(name), Some(Err(_))) {
            failed = true;
        }
        if matches!(proxy_outcomes.get(name), Some(Err(_))) {
            failed = true;
        }
        Ui::say(&format!("{name}:"), 1);
        Ui::say(
            &format!(
                "jiji-agent: {} (required v{}) -> {}",
                describe_found(&read.agent),
                crate::version_requirements::AGENT_BUILD_VERSION,
                summary_result(read.agent.status, agent_outcomes.get(name))
            ),
            2,
        );
        Ui::say(
            &format!(
                "jiji-proxy: {} (required v{}) -> {}",
                describe_found(&read.proxy),
                jiji_network::PROXY_VERSION,
                summary_result(read.proxy.status, proxy_outcomes.get(name))
            ),
            2,
        );
    }

    Ui::section("Diagnostics:");
    if let Err(error) =
        crate::commands::network::diagnostics::run(environment, config_file, hosts, false).await
    {
        let mut fallback = "jiji network diagnostics".to_string();
        if let Some(environment) = environment {
            fallback.push_str(&format!(" -e {environment}"));
        }
        if let Some(hosts) = hosts {
            fallback.push_str(&format!(" -H {hosts}"));
        }
        Ui::warn(&format!(
            "Could not run diagnostics automatically: {error}. Run `{fallback}` to check host health."
        ));
    }

    Ui::say(
        "Run 'jiji server upgrade' again for each other environment configuration (-e staging, -e production, ...).",
        1,
    );

    if failed {
        anyhow::bail!(
            "Server upgrade did not complete cleanly for every host; see the summary above."
        );
    }

    Ui::success_elapsed("Server upgrade complete.", started_at.elapsed());
    Ok(())
}

/// The final summary's per-component result: the same detail string the live apply-phase row
/// already printed, so the summary reflects the actual outcome rather than silently repeating the
/// pre-upgrade read under a "Summary" heading (a component that was upgraded shows "upgraded ..."
/// here, not the stale previous version this row's `describe_found` also displays).
/// One `server_upgrade` audit entry per component: the message folds the version read and the
/// upgrade outcome into the same shape for both jiji-agent and jiji-proxy.
async fn audit_component(
    session: &SshSession,
    project: &str,
    started_at: std::time::Instant,
    component: &str,
    status: VersionStatus,
    outcome: Option<&Result<String, String>>,
) {
    let message = match status {
        VersionStatus::Unavailable => format!("{component} unavailable"),
        _ => match outcome {
            Some(Ok(detail)) => format!("{component} {detail}"),
            Some(Err(error)) => format!("{component} failed: {error}"),
            None if matches!(status, VersionStatus::NotResponding) => {
                format!("{component} not responding")
            }
            None => format!("{component} not attempted"),
        },
    };
    audit::record(
        session,
        project,
        "server_upgrade",
        if matches!(outcome, Some(Err(_)))
            || matches!(status, VersionStatus::Unavailable)
            || (matches!(status, VersionStatus::NotResponding) && outcome.is_none())
        {
            AuditStatus::Failed
        } else {
            AuditStatus::Success
        },
        message,
        Some(&LockScope::HostRuntime.to_string()),
        None,
        Some(started_at.elapsed()),
    )
    .await;
}

fn summary_result(status: VersionStatus, outcome: Option<&Result<String, String>>) -> String {
    if matches!(status, VersionStatus::Unavailable) {
        return "unavailable".to_string();
    }
    match outcome {
        Some(Ok(detail)) => detail.clone(),
        Some(Err(error)) => format!("failed: {error}"),
        None if matches!(status, VersionStatus::NotResponding) => "not responding".to_string(),
        None => "not attempted".to_string(),
    }
}

fn plan_action(status: VersionStatus, is_agent: bool) -> &'static str {
    match (status, is_agent) {
        (VersionStatus::Outdated, _) => "upgrade",
        (VersionStatus::Current, _) => "refresh config",
        (VersionStatus::Unknown, _) => "refresh config (unparseable version)",
        (VersionStatus::Ahead, true) => "refresh config (ahead of required, binary not touched)",
        (VersionStatus::Ahead, false) => "keep (ahead of required)",
        (VersionStatus::NotResponding, true) => "repair (reinstall and restart)",
        (VersionStatus::NotResponding, false) => "repair (start or recreate)",
        (VersionStatus::Unavailable, _) => "skip (unavailable)",
    }
}

/// Applies agent version-comparison results for `targets` (already filtered to reachable,
/// non-`Unavailable`-agent hosts): resolves a binary source the same way `server setup` does,
/// enrolls every target through the shared `gather_membership_view`/`enroll_agent_targets`
/// machinery, then calls `agent_install::ensure_agent` per host -- passing a real binary path only
/// for `Current`/`Outdated`/`NotResponding` (an `Ahead`/`Unknown` host always gets
/// `binary_path: None`, refreshing config/unit/membership without ever touching its binary).
#[allow(clippy::too_many_arguments)]
async fn upgrade_agents(
    config: &Config,
    config_path: &std::path::Path,
    network_plan: &jiji_network::NetworkPlan,
    targets: &[(String, NamedServer)],
    ssh: &jiji_config::Ssh,
    lock_sessions: &BTreeMap<String, Arc<SshSession>>,
    agent_reads: &BTreeMap<String, ComponentRead>,
    reports: &BTreeMap<String, InstallReport>,
    ahead_names: &BTreeSet<String>,
) -> anyhow::Result<(ComponentOutcomes, Vec<String>)> {
    // The full set of hosts this run already holds a `HostRuntime` lock (and an open session)
    // on -- not just `targets` (which excludes `Ahead`/agent-`Unavailable` hosts): using the
    // narrower set here made `gather_membership_view`'s fast path skip an already-connected
    // host's own session and fall through to a second, redundant connection via
    // `gather_membership`'s mesh-wide fallback below, exactly what the SSH Connection
    // Management docs warn can trip `ufw limit ssh` on repeated runs.
    let target_names: BTreeSet<String> = lock_sessions.keys().cloned().collect();
    let recovery_epoch = crate::recovery_epoch::read(config_path)?;
    let scope = MembershipScope::new(config.project.clone(), recovery_epoch);
    let view = gather_membership_view(config, ssh, lock_sessions, &target_names, &scope).await;
    let (prepared, records, enroll_failures) = enroll_agent_targets(
        config,
        network_plan,
        targets,
        ssh,
        recovery_epoch,
        &scope,
        view,
    )
    .await?;

    let mut outcomes: ComponentOutcomes = BTreeMap::new();
    for (name, error) in enroll_failures {
        outcomes.insert(name, Err(error));
    }

    // Tracks every host reached below through a session opened specifically for enrollment
    // (`prepared`'s own connection, separate from `lock_sessions`) so the follow-up loop after
    // it never pushes a second time through `lock_sessions`' own still-open session for the same
    // host.
    let mut directly_reached: BTreeSet<String> = BTreeSet::new();

    for (name, session, mesh_config) in prepared {
        directly_reached.insert(name.clone());
        let read = agent_reads.get(&name);
        // `Ahead` never reaches this loop at all: the caller (`run`) excludes it from `targets`
        // entirely, matching the documented "ahead of required -> never touched" contract --
        // `ensure_agent` unconditionally stops the unit, rewrites its config, and re-imports
        // membership regardless of `binary_path`, so the only way to genuinely never touch an
        // ahead-of-required host is to never call it for one.
        let status = read
            .map(|read| read.status)
            .unwrap_or(VersionStatus::Unknown);
        let result = agent_install::ensure_agent(
            &session,
            config.builder.engine,
            &config.project,
            &mesh_config,
            &records,
        )
        .await;
        match result {
            Ok(agent_result) => {
                if let Err(error) = crate::commands::network::membership::push_membership(
                    &session,
                    &config.project,
                    &records,
                )
                .await
                {
                    outcomes.insert(name.clone(), Err(error.to_string()));
                } else {
                    let version = reports
                        .get(&name)
                        .map_or(crate::version_requirements::AGENT_BUILD_VERSION, |report| {
                            report.version.as_str()
                        });
                    let upgraded_detail = format!(
                        "upgraded {} -> v{}",
                        read.map(describe_found)
                            .unwrap_or_else(|| "unknown".to_string()),
                        version
                    );
                    // Already replaced by `upgrade_hosts`, unless the host runs a newer one.
                    let binary_replaced = agent_result.binary_replaced
                        || reports
                            .get(&name)
                            .is_some_and(|report| report.upgraded_project(&config.project));
                    let detail = match status {
                        VersionStatus::NotResponding if binary_replaced => {
                            format!("reinstalled v{version} and restarted")
                        }
                        VersionStatus::NotResponding => "restarted".to_string(),
                        VersionStatus::Outdated => upgraded_detail,
                        _ if binary_replaced => "binary upgraded".to_string(),
                        _ => "already current, config refreshed".to_string(),
                    };
                    outcomes.insert(name.clone(), Ok(detail));
                }
            }
            Err(error) => {
                outcomes.insert(name.clone(), Err(error.to_string()));
            }
        }
        session.close().await;
    }

    // Every other host this run holds a `HostRuntime` lock on -- agent-unreachable via `Health`
    // (never in `targets` at all), or one that failed partway through `enroll_agent_targets`
    // (that attempt's own separate connection is already closed, but its `lock_sessions` entry
    // never was) -- still has an already-open session right here. Push membership directly
    // through it instead of leaving it to `push_membership_everywhere`'s mesh-wide fallback
    // below: that fallback would otherwise either open a second, redundant connection to a host
    // already connected this run, or (now that `target_names` covers every locked host, see
    // above) never reach it at all. An enroll failure's outcome is left as the more specific
    // error already recorded above; every other host gets its push result recorded fresh.
    //
    // `Ahead` is skipped here, same as everywhere else in this function: the documented
    // "ahead of required -> never touched" contract covers membership too, so an ahead host's
    // still-open session is used above only to *read* its membership (harmless), never to push
    // to it -- it stays excluded from `push_membership_everywhere` below via `target_names`
    // (which is `lock_sessions.keys()`, not filtered to `targets`) too, so it gets no push from
    // either path.
    for (name, session) in lock_sessions {
        if directly_reached.contains(name) || ahead_names.contains(name) {
            continue;
        }
        match crate::commands::network::membership::push_membership(
            session,
            &config.project,
            &records,
        )
        .await
        {
            Ok(()) => {
                outcomes
                    .entry(name.clone())
                    .or_insert_with(|| Ok("membership refreshed".to_string()));
            }
            Err(error) => {
                outcomes
                    .entry(name.clone())
                    .or_insert_with(|| Err(error.to_string()));
            }
        }
    }

    // Never `?` here: every host already processed above has a real outcome sitting in
    // `outcomes` (upgraded, refreshed, or a per-host failure) that the caller still needs to
    // print and audit. Propagating a mesh-wide push failure at this point discarded that
    // already-completed, audit-worthy work along with it -- the caller's `?` on this whole
    // function would abort before it ever reached its own audit-recording loop, so a mid-run
    // failure here silently erased the audit trail for hosts that had already been upgraded.
    // Its own failure is instead returned as a "problem" the caller folds into whether the
    // overall command fails, matching `jiji server setup`'s `?`-propagated posture for the same
    // failure rather than only ever warning about it.
    let mut problems = Vec::new();
    match crate::commands::network::membership::push_membership_everywhere(
        config,
        ssh,
        &records,
        &target_names,
    )
    .await
    {
        Ok(push_outcome) => {
            for (name, error) in &push_outcome.unreachable {
                Ui::say(&format!("{name}: membership not yet current ({error})"), 1);
            }
        }
        Err(error) => {
            let message = format!("could not push membership to the rest of the mesh: {error}");
            Ui::warn(&format!(
                "{message}. Hosts upgraded above were still upgraded; run `jiji server upgrade` again once this is resolved."
            ));
            problems.push(message);
        }
    }

    Ok((outcomes, problems))
}

/// Brings every project's agent on each host up to date and gives the shared proxy to the host
/// agent. One host at a time, so a bad release stops at the first one it breaks.
async fn upgrade_hosts(
    config: &Config,
    targets: &BTreeMap<String, ComponentRead>,
    sessions: &BTreeMap<String, Arc<SshSession>>,
    binary_source: &AgentBinarySource,
) -> (BTreeMap<String, InstallReport>, BTreeMap<String, String>) {
    let mut reports = BTreeMap::new();
    let mut errors: BTreeMap<String, String> = BTreeMap::new();
    let mut failed_host: Option<&String> = None;
    for name in targets.keys() {
        if let Some(failed) = failed_host {
            errors.insert(
                name.clone(),
                format!("not attempted, because {failed} failed"),
            );
            continue;
        }
        let Some(session) = sessions.get(name) else {
            continue;
        };
        match crate::host_agent::install(
            session,
            config.builder.engine,
            &config.project,
            binary_source,
        )
        .await
        {
            Ok(report) => {
                for upgraded in &report.upgraded {
                    Ui::result_ok(name, &format!("jiji-agent for {upgraded}"));
                }
                for warning in &report.warnings {
                    Ui::result_warn(name, warning);
                }
                Ui::result_ok(name, &format!("host agent v{}", report.version));
                reports.insert(name.clone(), report);
            }
            Err(error) => {
                Ui::result_error(name, &error.to_string());
                failed_host = Some(name);
                errors.insert(name.clone(), error.to_string());
            }
        }
    }
    (reports, errors)
}

async fn check_proxies(
    config: &Config,
    reads: &BTreeMap<String, HostRead>,
    reports: &BTreeMap<String, InstallReport>,
    sessions: &BTreeMap<String, Arc<SshSession>>,
) -> ComponentOutcomes {
    let mut outcomes: ComponentOutcomes = BTreeMap::new();
    for (name, read) in reads {
        if matches!(read.agent.status, VersionStatus::Ahead) {
            outcomes.insert(
                name.clone(),
                Ok("is managed by a newer jiji-agent, not touched".to_string()),
            );
            continue;
        }
        let (Some(_), Some(session)) = (reports.get(name), sessions.get(name)) else {
            continue;
        };
        let ready =
            crate::host_agent::wait_ready(session, config.builder.engine, &config.project).await;
        outcomes.insert(
            name.clone(),
            ready
                .map(|()| match read.proxy.status {
                    VersionStatus::Outdated => {
                        format!("upgraded, now v{}", jiji_network::PROXY_VERSION)
                    }
                    VersionStatus::Ahead => "is ahead of required version, not touched".to_string(),
                    VersionStatus::Current | VersionStatus::Unknown => {
                        "already current".to_string()
                    }
                    VersionStatus::NotResponding | VersionStatus::Unavailable => {
                        "started".to_string()
                    }
                })
                .map_err(|error| error.to_string()),
        );
    }
    outcomes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_found_version_is_outdated() {
        assert_eq!(compare_versions("0.4.9", "0.6.4"), VersionStatus::Outdated);
    }

    #[test]
    fn an_equal_found_version_is_current() {
        assert_eq!(compare_versions("0.6.4", "0.6.4"), VersionStatus::Current);
    }

    #[test]
    fn a_newer_found_version_is_ahead() {
        assert_eq!(compare_versions("0.7.0", "0.6.4"), VersionStatus::Ahead);
    }

    #[test]
    fn an_unparseable_found_version_is_unknown() {
        assert_eq!(
            compare_versions("not-a-version", "0.6.4"),
            VersionStatus::Unknown
        );
    }

    #[test]
    fn an_unparseable_required_version_is_unknown() {
        assert_eq!(
            compare_versions("0.6.4", "also-not-a-version"),
            VersionStatus::Unknown
        );
    }

    #[test]
    fn classify_maps_a_read_error_to_not_responding() {
        let read = classify(Err("connection refused".to_string()), "0.6.4");
        assert_eq!(read.status, VersionStatus::NotResponding);
        assert_eq!(read.found, None);
    }

    #[test]
    fn classify_maps_a_successful_read_through_compare_versions() {
        let read = classify(Ok("0.6.4".to_string()), "0.6.4");
        assert_eq!(read.status, VersionStatus::Current);
        assert_eq!(read.found, Some("0.6.4".to_string()));
    }
}
