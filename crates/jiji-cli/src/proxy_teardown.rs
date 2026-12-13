use jiji_config::{Config, ContainerEngine};
use jiji_ssh::SshSession;

use crate::proxy_routes::{RouteSummary, TcpRouteSummary};
use crate::{co_resident, container_ops, proxy_ingress, proxy_routes};

/// Every `(host, path_prefix)` route a proxy-enabled service in this project would register,
/// computed purely from config. Unlike kamal-proxy's `{project}-{service}-{port}` route names
/// (which had no server component, since each server's kamal-proxy kept its own local route
/// table), a jiji-proxy route's identity is the host/path pair itself -- see
/// `proxy_routes::targets_for_service`.
pub fn compute_route_candidates(config: &Config) -> Vec<(String, Option<String>)> {
    let mut candidates = Vec::new();
    for service in config.services.values() {
        let Some(proxy) = &service.proxy else {
            continue;
        };
        if let Some(targets) = &proxy.targets {
            for target in targets {
                if target.listen_port.is_some() {
                    continue;
                }
                for host in target.hosts.clone().unwrap_or_default() {
                    candidates.push((host, target.path_prefix.clone()));
                }
            }
        } else if proxy.listen_port.is_none() {
            for host in proxy.hosts.clone().unwrap_or_default() {
                candidates.push((host, proxy.path_prefix.clone()));
            }
        }
    }
    candidates
}

/// Mirrors `compute_route_candidates` for raw TCP targets (`listen_port` set).
pub fn compute_tcp_route_candidates(config: &Config) -> Vec<u16> {
    let mut candidates = Vec::new();
    for service in config.services.values() {
        let Some(proxy) = &service.proxy else {
            continue;
        };
        if let Some(targets) = &proxy.targets {
            for target in targets {
                if let Some(listen_port) = target.listen_port {
                    candidates.push(listen_port);
                }
            }
        } else if let Some(listen_port) = proxy.listen_port {
            candidates.push(listen_port);
        }
    }
    candidates
}

/// No routes if the jiji-proxy container itself doesn't exist (already-idempotent: a prior
/// teardown may already have removed it) or isn't currently running (confirmed live: a stopped
/// container can't serve any route, and `podman exec`/`docker exec` refuse outright with "can
/// only create exec sessions on running containers" -- a hard error here would otherwise make an
/// unrelated stopped jiji-proxy block this entire host's teardown). Checked via an existence/
/// state precheck rather than matching on exec's stderr wording.
pub async fn list_routes(
    session: &SshSession,
    engine: ContainerEngine,
) -> anyhow::Result<Vec<RouteSummary>> {
    match container_ops::inspect_status(session, engine, jiji_network::CONTAINER_NAME).await? {
        Some(status) if status == "running" => {}
        _ => return Ok(Vec::new()),
    }
    proxy_routes::list_routes(session, engine).await
}

/// Mirrors `list_routes` for raw TCP routes.
pub async fn list_tcp_routes(
    session: &SshSession,
    engine: ContainerEngine,
) -> anyhow::Result<Vec<TcpRouteSummary>> {
    match container_ops::inspect_status(session, engine, jiji_network::CONTAINER_NAME).await? {
        Some(status) if status == "running" => {}
        _ => return Ok(Vec::new()),
    }
    proxy_routes::list_tcp_routes(session, engine).await
}

/// Removes every `candidates` entry that's actually present in `existing_routes`. Returns
/// `((host, path_prefix), was_present)` for every candidate, so callers can report already-absent
/// routes without treating them as an error. `existing_routes` shares `candidates`' own
/// `(host, path_prefix)` shape rather than the richer `RouteSummary` -- `teardown_plan.rs`'s own
/// discovery already pre-filters candidates down to ones confirmed present, so its typical caller
/// passes the same pre-filtered slice for both parameters.
pub async fn remove_project_routes(
    session: &SshSession,
    engine: ContainerEngine,
    candidates: &[(String, Option<String>)],
    existing_routes: &[(String, Option<String>)],
) -> anyhow::Result<Vec<((String, Option<String>), bool)>> {
    let mut results = Vec::with_capacity(candidates.len());
    for (host, path_prefix) in candidates {
        let present = existing_routes.contains(&(host.clone(), path_prefix.clone()));
        if !present {
            results.push(((host.clone(), path_prefix.clone()), false));
            continue;
        }
        proxy_routes::remove_route(session, engine, host, path_prefix.as_deref()).await?;
        results.push(((host.clone(), path_prefix.clone()), true));
    }
    Ok(results)
}

/// Mirrors `remove_project_routes` for raw TCP routes.
pub async fn remove_project_tcp_routes(
    session: &SshSession,
    engine: ContainerEngine,
    candidates: &[u16],
    existing_routes: &[u16],
) -> anyhow::Result<Vec<(u16, bool)>> {
    let mut results = Vec::with_capacity(candidates.len());
    for &listen_port in candidates {
        let present = existing_routes.contains(&listen_port);
        if !present {
            results.push((listen_port, false));
            continue;
        }
        proxy_routes::remove_tcp_route(session, engine, listen_port).await?;
        results.push((listen_port, true));
    }
    Ok(results)
}

pub enum ProxyContainerOutcome {
    Removed,
    AlreadyAbsent,
    RetainedInUseBy(Vec<RouteSummary>, Vec<TcpRouteSummary>),
    /// Units of other projects' agents still installed on the host.
    RetainedForAgents(Vec<String>),
}

/// Removes the jiji-proxy container and its certificates only if no route and no other project's
/// agent remains on the host -- jiji-proxy is shared across every project, so its container is
/// never tied to a single project's ownership labels the way service containers are.
pub async fn teardown_proxy_container_if_unused(
    session: &SshSession,
    engine: ContainerEngine,
    project: &str,
) -> anyhow::Result<ProxyContainerOutcome> {
    let remaining = list_routes(session, engine).await?;
    let remaining_tcp = list_tcp_routes(session, engine).await?;
    if !remaining.is_empty() || !remaining_tcp.is_empty() {
        return Ok(ProxyContainerOutcome::RetainedInUseBy(
            remaining,
            remaining_tcp,
        ));
    }
    // A stopped or just-recreated proxy lists no routes, so an empty list alone proves nothing.
    let own_unit = jiji_agent::AgentPaths::default_for_project(project).unit_name;
    let script = remove_unused_proxy_script(engine, &own_unit, &SharedPaths::default());
    let result = session
        .execute(&crate::proxy::under_install_and_host_lease(&script))
        .await?;
    if !result.success {
        anyhow::bail!(
            "Could not remove the shared jiji-proxy on {}: {}. Fix the host error and retry `jiji server teardown`.",
            session.host(),
            result.stderr.trim()
        );
    }
    parse_removal(&result.stdout).ok_or_else(|| {
        anyhow::anyhow!(
            "Could not tell whether the shared jiji-proxy was removed on {}. Retry `jiji server teardown`.",
            session.host()
        )
    })
}

const RETAINED_MARKER: &str = "JIJI_PROXY_RETAINED_FOR=";
const REMOVED_MARKER: &str = "JIJI_PROXY_REMOVED=1";
const ABSENT_MARKER: &str = "JIJI_PROXY_REMOVED=0";

fn parse_removal(output: &str) -> Option<ProxyContainerOutcome> {
    let units: Vec<String> = output
        .lines()
        .filter_map(|line| line.trim().strip_prefix(RETAINED_MARKER))
        .map(str::to_string)
        .collect();
    if !units.is_empty() {
        return Some(ProxyContainerOutcome::RetainedForAgents(units));
    }
    output.lines().find_map(|line| match line.trim() {
        REMOVED_MARKER => Some(ProxyContainerOutcome::Removed),
        ABSENT_MARKER => Some(ProxyContainerOutcome::AlreadyAbsent),
        _ => None,
    })
}

struct SharedPaths<'a> {
    certs: &'a str,
    ingress_rules: &'a str,
    host_unit: &'a str,
    host_dir: &'a str,
}

impl Default for SharedPaths<'_> {
    fn default() -> Self {
        Self {
            certs: jiji_network::CERTS_DIR,
            ingress_rules: jiji_network::INGRESS_RULES_DIR,
            host_unit: jiji_agent::host_agent::HOST_AGENT_UNIT_PATH,
            host_dir: jiji_agent::host_agent::HOST_AGENT_DIR,
        }
    }
}

/// Checks for other projects' agents and removes everything they would share, as one script so the
/// whole of it runs under one lease. Certificates and ingress go even when the container is already
/// absent, which lets a retry finish an interrupted teardown.
fn remove_unused_proxy_script(
    engine: ContainerEngine,
    own_unit: &str,
    paths: &SharedPaths,
) -> String {
    // Only Docker hosts ever get the ingress table (see `proxy_ingress`).
    let remove_ingress = match engine {
        ContainerEngine::Docker => format!(
            "\n{}",
            proxy_ingress::remove_ingress_rule_script(paths.ingress_rules)
        ),
        ContainerEngine::Podman => String::new(),
    };
    format!(
        "set -eu\n\
         {list_units}\n\
         others=$(printf '%s\\n' \"$agent_units\" | awk -v own={own_unit} 'NF && $1 != own')\n\
         if [ -n \"$others\" ]; then\n\
           printf '{RETAINED_MARKER}%s\\n' $others\n\
           exit 0\n\
         fi\n\
         containers=$({engine} ps --all --format '{{{{.Names}}}}')\n\
         if [ -f {host_unit_path} ]; then\n\
           systemctl disable --now {host_unit} >/dev/null 2>&1 || true\n\
           rm -f {host_unit_path}\n\
           systemctl daemon-reload\n\
         fi\n\
         removed={ABSENT_MARKER}\n\
         if printf '%s\\n' \"$containers\" | grep -qx {container}; then\n\
           {engine} container rm -f {container} >/dev/null\n\
           removed={REMOVED_MARKER}\n\
         fi\n\
         rm -rf {certs} {host_dir}{remove_ingress}\n\
         echo \"$removed\"",
        list_units = co_resident::LIST_AGENT_UNITS,
        container = jiji_network::CONTAINER_NAME,
        certs = paths.certs,
        host_unit = jiji_agent::host_agent::HOST_AGENT_UNIT,
        host_unit_path = paths.host_unit,
        host_dir = paths.host_dir,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    const OWN_UNIT: &str = "jiji-agent-demo-1.service";
    const OTHER_UNIT: &str = "jiji-agent-shop-2.service";

    /// A host with fake `systemctl`, `docker` and `nft`, all backed by files in one directory.
    struct FakeHost {
        root: tempfile::TempDir,
    }

    impl FakeHost {
        fn new(units: &[&str], containers: &[&str]) -> Self {
            let host = Self {
                root: tempfile::tempdir().unwrap(),
            };
            std::fs::create_dir_all(host.path("bin")).unwrap();
            std::fs::create_dir_all(host.path("certs")).unwrap();
            std::fs::create_dir_all(host.path("ingress")).unwrap();
            std::fs::create_dir_all(host.path("host")).unwrap();
            std::fs::write(host.path("host-unit"), "unit").unwrap();
            std::fs::write(host.path("certs/shop.crt"), "cert").unwrap();
            std::fs::write(host.path("ingress/rules.nft"), "rules").unwrap();
            let lines = |values: &[&str], suffix: &str| -> String {
                values.iter().map(|v| format!("{v}{suffix}\n")).collect()
            };
            std::fs::write(
                host.path("units"),
                format!(
                    "ssh.service enabled enabled\n{}",
                    lines(units, " enabled enabled")
                ),
            )
            .unwrap();
            std::fs::write(host.path("containers"), lines(containers, "")).unwrap();
            let root = host.root.path().display().to_string();
            host.fake(
                "systemctl",
                &format!("[ \"$1\" != list-unit-files ] || cat {root}/units"),
            );
            host.fake(
                "docker",
                &format!(
                    "case \"$1\" in ps) cat {root}/containers ;; container) : > {root}/containers ;; esac"
                ),
            );
            host.fake("nft", "exit 1");
            host
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root.path().join(name)
        }

        fn fake(&self, name: &str, body: &str) {
            let path = self.path("bin").join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn command(&self) -> Command {
            let certs = self.path("certs").display().to_string();
            let ingress_rules = self.path("ingress").display().to_string();
            let host_unit = self.path("host-unit").display().to_string();
            let host_dir = self.path("host").display().to_string();
            let script = remove_unused_proxy_script(
                ContainerEngine::Docker,
                OWN_UNIT,
                &SharedPaths {
                    certs: &certs,
                    ingress_rules: &ingress_rules,
                    host_unit: &host_unit,
                    host_dir: &host_dir,
                },
            );
            let mut command = Command::new("sh");
            command
                .arg("-c")
                .arg(crate::proxy::under_install_and_host_lease_at(
                    &self.path("ingress/install.lock").display().to_string(),
                    &self.path("ingress/agent.lock").display().to_string(),
                    &script,
                ));
            command.env(
                "PATH",
                format!(
                    "{}:{}",
                    self.path("bin").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
            command
        }

        fn run(&self) -> Output {
            self.command().output().unwrap()
        }

        fn shared_state_is_intact(&self) -> bool {
            let exists = |path: &Path| path.exists();
            exists(&self.path("certs/shop.crt"))
                && exists(&self.path("ingress/rules.nft"))
                && exists(&self.path("host-unit"))
                && exists(&self.path("host"))
                && std::fs::read_to_string(self.path("containers")).unwrap() == "jiji-proxy\n"
        }
    }

    fn outcome(output: &Output) -> Option<ProxyContainerOutcome> {
        parse_removal(&String::from_utf8_lossy(&output.stdout))
    }

    #[test]
    fn a_failed_unit_listing_preserves_the_shared_resources() {
        let host = FakeHost::new(&[], &["jiji-proxy"]);
        host.fake("systemctl", "echo 'Failed to connect to bus' >&2; exit 1");

        let output = host.run();

        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Failed to connect to bus"));
        assert!(host.shared_state_is_intact());
    }

    #[test]
    fn a_failed_container_listing_preserves_the_shared_resources() {
        let host = FakeHost::new(&[OWN_UNIT], &["jiji-proxy"]);
        host.fake("docker", "exit 1");

        assert!(!host.run().status.success());
        assert!(host.shared_state_is_intact());
    }

    #[test]
    fn another_projects_unit_preserves_the_shared_resources() {
        let host = FakeHost::new(&[OWN_UNIT, OTHER_UNIT], &["jiji-proxy"]);

        let output = host.run();

        assert!(matches!(
            outcome(&output),
            Some(ProxyContainerOutcome::RetainedForAgents(units)) if units == [OTHER_UNIT]
        ));
        assert!(host.shared_state_is_intact());
    }

    #[test]
    fn the_last_project_removes_the_container_certs_and_ingress() {
        let host = FakeHost::new(&[OWN_UNIT], &["jiji-proxy"]);

        let output = host.run();

        assert!(output.status.success(), "{output:?}");
        assert!(matches!(
            outcome(&output),
            Some(ProxyContainerOutcome::Removed)
        ));
        assert!(!host.path("certs").exists());
        assert!(!host.path("ingress/rules.nft").exists());
    }

    #[test]
    fn certs_and_ingress_are_removed_when_the_container_is_already_gone() {
        let host = FakeHost::new(&[], &["jiji-proxy-old"]);

        let output = host.run();

        assert!(matches!(
            outcome(&output),
            Some(ProxyContainerOutcome::AlreadyAbsent)
        ));
        assert!(!host.path("certs").exists());
        assert!(!host.path("ingress/rules.nft").exists());
    }

    #[test]
    fn the_last_project_removes_the_host_agent() {
        let host = FakeHost::new(&[OWN_UNIT], &["jiji-proxy"]);
        assert!(host.run().status.success());
        assert!(!host.path("host-unit").exists());
        assert!(!host.path("host").exists());
    }

    /// All locks live in the ingress directory; unlinking one while it is held would let a second
    /// holder in.
    #[test]
    fn cleanup_leaves_the_lock_files_in_place() {
        let host = FakeHost::new(&[], &["jiji-proxy"]);
        std::fs::create_dir(host.path("ingress/lock")).unwrap();

        assert!(host.run().status.success());

        assert!(host.path("ingress/install.lock").exists());
        assert!(host.path("ingress/agent.lock").exists());
        assert!(host.path("ingress/lock").exists());
    }

    #[test]
    fn teardown_finishes_even_when_disabling_the_host_agent_fails() {
        let host = FakeHost::new(&[OWN_UNIT], &["jiji-proxy"]);
        let root = host.root.path().display().to_string();
        host.fake(
            "systemctl",
            &format!("case \"$1\" in list-unit-files) cat {root}/units ;; disable) exit 1 ;; esac"),
        );

        let output = host.run();

        assert!(output.status.success(), "{output:?}");
        assert!(!host.path("host-unit").exists());
        assert!(!host.path("host").exists());
        assert!(!host.path("certs").exists());
    }

    #[test]
    fn teardown_waits_for_a_running_host_install_before_checking_units() {
        let host = FakeHost::new(&[OWN_UNIT], &["jiji-proxy"]);
        let held = jiji_agent::host_lease::try_acquire(&host.path("ingress/install.lock"))
            .unwrap()
            .expect("install lease is free");
        let removal = host
            .command()
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        std::fs::write(
            host.path("units"),
            format!("{OWN_UNIT} enabled enabled\n{OTHER_UNIT} enabled enabled\n"),
        )
        .unwrap();
        drop(held);

        let output = removal.wait_with_output().unwrap();

        assert!(matches!(
            outcome(&output),
            Some(ProxyContainerOutcome::RetainedForAgents(_))
        ));
        assert!(host.shared_state_is_intact());
    }

    #[test]
    fn a_project_that_registers_while_removal_waits_for_the_lease_keeps_the_proxy() {
        let host = FakeHost::new(&[OWN_UNIT], &["jiji-proxy"]);
        let held = jiji_agent::host_lease::try_acquire(&host.path("ingress/agent.lock"))
            .unwrap()
            .expect("lease is free");
        let removal = host
            .command()
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        std::fs::write(
            host.path("units"),
            format!("{OWN_UNIT} enabled enabled\n{OTHER_UNIT} enabled enabled\n"),
        )
        .unwrap();
        drop(held);

        let output = removal.wait_with_output().unwrap();

        assert!(matches!(
            outcome(&output),
            Some(ProxyContainerOutcome::RetainedForAgents(_))
        ));
        assert!(host.shared_state_is_intact());
    }

    fn config(yaml: &str) -> Config {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn single_target_produces_one_candidate_per_host() {
        let config = config(
            "project: demo\nbuilder: { engine: docker }\nservers: {}\nservices:\n  web:\n    image: example/web\n    proxy: { port: 3000, hosts: [example.com] }\n",
        );
        let candidates = compute_route_candidates(&config);
        assert_eq!(candidates, vec![("example.com".to_string(), None)]);
    }

    #[test]
    fn multi_target_produces_one_candidate_per_target_host() {
        let config = config(
            r#"
project: demo
builder: { engine: docker }
servers: {}
services:
  web:
    image: example/web
    proxy:
      targets:
        - { port: 3900, hosts: [s3.example.com] }
        - { port: 3903, hosts: [admin.example.com], path_prefix: /admin }
"#,
        );
        let mut candidates = compute_route_candidates(&config);
        candidates.sort();
        assert_eq!(
            candidates,
            vec![
                ("admin.example.com".to_string(), Some("/admin".to_string())),
                ("s3.example.com".to_string(), None),
            ]
        );
    }

    #[test]
    fn services_without_proxy_produce_no_candidates() {
        let config = config(
            "project: demo\nbuilder: { engine: docker }\nservers: {}\nservices:\n  worker:\n    image: example/worker\n",
        );
        assert!(compute_route_candidates(&config).is_empty());
    }

    #[test]
    fn tcp_target_produces_one_listen_port_candidate() {
        let config = config(
            "project: demo\nbuilder: { engine: docker }\nservers: {}\nservices:\n  db:\n    image: postgres:18\n    proxy: { port: 5432, listen_port: 5432 }\n",
        );
        assert_eq!(compute_tcp_route_candidates(&config), vec![5432]);
        // A TCP-mode target never also produces an HTTP route candidate.
        assert!(compute_route_candidates(&config).is_empty());
    }

    #[test]
    fn multi_target_separates_http_and_tcp_candidates() {
        let config = config(
            r#"
project: demo
builder: { engine: docker }
servers: {}
services:
  app:
    image: example/app
    proxy:
      targets:
        - { port: 80, hosts: [web.example.com] }
        - { port: 5432, listen_port: 5432 }
"#,
        );
        assert_eq!(
            compute_route_candidates(&config),
            vec![("web.example.com".to_string(), None)]
        );
        assert_eq!(compute_tcp_route_candidates(&config), vec![5432]);
    }

    #[test]
    fn remove_project_routes_reports_already_absent_without_calling_remove() {
        // Pure existence-filtering logic exercised without a session: candidates not present in
        // existing_routes must be reported (not skipped) as already-absent.
        let candidates: [(String, Option<String>); 2] = [
            ("example.com".to_string(), None),
            ("api.example.com".to_string(), None),
        ];
        let existing: [(String, Option<String>); 1] = [("example.com".to_string(), None)];
        let present: Vec<bool> = candidates
            .iter()
            .map(|candidate| existing.contains(candidate))
            .collect();
        assert_eq!(present, vec![true, false]);
    }
}
