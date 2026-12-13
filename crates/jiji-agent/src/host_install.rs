//! Moves a host to the host agent: upgrades every project's agent that is older than this binary,
//! installs the host agent, and hands it the shared proxy. Either all of it succeeds or the host
//! goes back to what it was.
//!
//! Runs on the host as one command. Every change is preceded by a backup and a journal entry, so a
//! run that was killed is undone by the next one.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::engine::Engine;
use crate::host_agent::{HostStatus, HOST_AGENT_UNIT};
use crate::paths::{AgentPaths, PROXY_ROUTES_FILE};
use crate::runtime::{MeshConfig, ProxyRouteSpec, RouteSpecs, TcpRouteSpec};
use crate::{host_agent, host_lease, local_reconcile, systemd};

const ROLLBACK_DIR: &str = "rollback";
const JOURNAL_FILE: &str = "journal.json";
const HOST_BACKUP: &str = "host";
const CRASH_LOOP_RESTARTS: u32 = 3;

#[derive(Debug, Clone)]
pub struct HostInstall {
    pub engine: Engine,
    /// The binary every agent is upgraded to.
    pub binary: PathBuf,
    pub version: String,
    pub agent_root: PathBuf,
    pub host_dir: PathBuf,
    pub install_lock: PathBuf,
    pub unit_dir: PathBuf,
    pub systemctl: PathBuf,
    /// Where the CLI keeps `.jiji/{project}/locks`.
    pub home: PathBuf,
    /// The project whose command is running this; its own locks are expected.
    pub own_project: Option<String>,
    pub agent_timeout: Duration,
    pub proxy_timeout: Duration,
    pub lock_timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallReport {
    pub version: String,
    /// `project: old -> new` for every agent this run upgraded.
    #[serde(default)]
    pub upgraded: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    /// The host already runs a newer host agent, which was left alone.
    #[serde(default)]
    pub kept_newer: bool,
}

impl InstallReport {
    pub fn upgraded_project(&self, project: &str) -> bool {
        let prefix = format!("{project}: ");
        self.upgraded.iter().any(|entry| entry.starts_with(&prefix))
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Journal {
    /// Whether a host agent was installed before this run; its files are under `host`.
    host_existed: bool,
    /// Project directories changed by this run, in order.
    projects: Vec<JournalProject>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalProject {
    project: String,
    was_active: bool,
    /// Set once `state` is fully copied; before that the live state is still the original.
    state_saved: bool,
}

struct InstalledProject {
    paths: AgentPaths,
    slug: String,
    config: MeshConfig,
    version: Option<String>,
    active: bool,
}

fn release_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim().split('.').map(|part| part.parse().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

fn older(found: Option<&str>, than: &str) -> bool {
    match (found.and_then(release_version), release_version(than)) {
        (Some(found), Some(than)) => found < than,
        // Agents before v0.7.0 cannot report a version.
        (None, _) => true,
        (Some(_), None) => false,
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl HostInstall {
    fn rollback_dir(&self) -> PathBuf {
        self.host_dir.join(ROLLBACK_DIR)
    }

    fn journal_path(&self) -> PathBuf {
        self.rollback_dir().join(JOURNAL_FILE)
    }

    fn host_binary(&self) -> PathBuf {
        self.host_dir.join("bin").join("jiji-agent")
    }

    fn host_unit(&self) -> PathBuf {
        self.unit_dir.join(HOST_AGENT_UNIT)
    }

    fn unit_path(&self, paths: &AgentPaths) -> PathBuf {
        self.unit_dir.join(&paths.unit_name)
    }

    pub async fn run(&self) -> Result<InstallReport, String> {
        create_private_dir(&self.host_dir)?;
        let _lease = self.acquire_lease().await?;
        if self.journal_path().exists() {
            self.roll_back().await.map_err(|error| {
                format!("an earlier upgrade of this host was interrupted and could not be undone: {error}")
            })?;
        }

        let mut report = InstallReport {
            version: self.version.clone(),
            upgraded: Vec::new(),
            warnings: Vec::new(),
            kept_newer: false,
        };
        let host_version = binary_version(&self.host_binary()).await;
        if host_version.is_some()
            && older(
                Some(&self.version),
                host_version.as_deref().unwrap_or_default(),
            )
        {
            report.kept_newer = true;
            report.version = host_version.unwrap_or_default();
            return Ok(report);
        }

        // Everything that can fail without changing the host comes first.
        let projects = self.installed_projects().await?;
        self.wait_until_idle(&projects).await?;
        report.warnings = self.record_live_routes(&projects).await;

        match self.apply(&projects, &mut report).await {
            Ok(()) => {
                remove_dir(&self.rollback_dir())?;
                Ok(report)
            }
            Err(error) => match self.roll_back().await {
                Ok(()) => Err(format!(
                    "{error}. Every agent on this host was put back as it was"
                )),
                Err(rollback) => Err(format!(
                    "{error}. Undoing the upgrade also failed: {rollback}. Run the command again to retry the rollback"
                )),
            },
        }
    }

    async fn acquire_lease(&self) -> Result<host_lease::HostLeaseGuard, String> {
        let deadline = tokio::time::Instant::now() + self.lock_timeout;
        loop {
            let lease = host_lease::try_acquire(&self.install_lock).map_err(|error| {
                format!("could not lock {}: {error}", self.install_lock.display())
            })?;
            if let Some(lease) = lease {
                return Ok(lease);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(
                    "another upgrade of this host is still running; wait for it to finish and retry"
                        .to_string(),
                );
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn installed_projects(&self) -> Result<Vec<InstalledProject>, String> {
        let entries = match std::fs::read_dir(&self.agent_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(format!(
                    "could not read {}: {error}",
                    self.agent_root.display()
                ))
            }
        };
        let mut directories = Vec::new();
        for entry in entries {
            directories.push(entry.map_err(|error| error.to_string())?.path());
        }
        directories.sort();

        let mut projects = Vec::new();
        for directory in directories {
            let mesh_path = directory.join("mesh.json");
            if !mesh_path.is_file() {
                continue;
            }
            let describe = |error: String| {
                format!(
                    "could not read {}: {error}. Run `jiji server setup` from that project, or remove {} if it no longer uses this host, then retry",
                    mesh_path.display(),
                    directory.display()
                )
            };
            let bytes = std::fs::read(&mesh_path).map_err(|error| describe(error.to_string()))?;
            let config: MeshConfig =
                serde_json::from_slice(&bytes).map_err(|error| describe(error.to_string()))?;
            config
                .validate(&config.project_id)
                .map_err(|error| describe(error.to_string()))?;
            let paths = AgentPaths::for_project(&config.project_id, &self.agent_root);
            if paths.project_dir != directory || !self.unit_path(&paths).exists() {
                continue;
            }
            projects.push(InstalledProject {
                slug: file_name(&directory),
                version: binary_version(&paths.binary_path).await,
                active: self.is_active(&paths.unit_name).await,
                paths,
                config,
            });
        }
        Ok(projects)
    }

    fn is_outdated(&self, project: &InstalledProject) -> bool {
        older(project.version.as_deref(), &self.version)
            // Two builds of one version, which only happens during development.
            || (project.version.as_deref() == Some(&self.version)
                && std::fs::read(&project.paths.binary_path).ok()
                    != std::fs::read(&self.binary).ok())
    }

    /// Upgrading an agent restarts it, which would fail a deploy that is talking to it.
    async fn wait_until_idle(&self, projects: &[InstalledProject]) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + self.lock_timeout;
        loop {
            let busy: Vec<&str> = projects
                .iter()
                .filter(|project| self.is_outdated(project))
                .map(|project| project.config.project_id.as_str())
                .filter(|project| self.own_project.as_deref() != Some(project))
                .filter(|project| holds_lock(&self.home.join(".jiji").join(project).join("locks")))
                .collect();
            if busy.is_empty() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "another jiji command is still running for {}; wait for it to finish, or clear a stale lock with `jiji lock release` from that project, and retry",
                    busy.join(", ")
                ));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// Older CLIs applied routes without saving them, so they exist only in the running proxy and
    /// would be lost when it is replaced.
    async fn record_live_routes(&self, projects: &[InstalledProject]) -> Vec<String> {
        let mut warnings = Vec::new();
        let http: Vec<LiveRoute> = match self.live_routes("route").await {
            Ok(routes) => routes,
            Err(error) => {
                warnings.push(error);
                Vec::new()
            }
        };
        let tcp: Vec<LiveTcpRoute> = match self.live_routes("tcp-route").await {
            Ok(routes) => routes,
            Err(error) => {
                warnings.push(error);
                Vec::new()
            }
        };
        if http.is_empty() && tcp.is_empty() {
            return warnings;
        }
        for project in projects {
            let path = project.paths.project_dir.join(PROXY_ROUTES_FILE);
            let result =
                local_reconcile::load_route_specs(&path, &project.config).and_then(|mut specs| {
                    if add_unrecorded(&mut specs, &project.config, &http, &tcp) {
                        write_atomic(
                            &path,
                            &serde_json::to_vec(&specs).map_err(|e| e.to_string())?,
                        )?;
                    }
                    Ok(())
                });
            if let Err(error) = result {
                warnings.push(format!("{}: {error}", project.config.project_id));
            }
        }
        warnings
    }

    async fn live_routes<T: serde::de::DeserializeOwned>(
        &self,
        command: &str,
    ) -> Result<Vec<T>, String> {
        let engine = self.engine.as_str();
        let running = Command::new(engine)
            .args([
                "inspect",
                jiji_network::CONTAINER_NAME,
                "--format",
                "{{.State.Status}}",
            ])
            .output()
            .await
            .is_ok_and(|output| {
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).trim() == "running"
            });
        if !running {
            return Ok(Vec::new());
        }
        let mut exec = Command::new(engine);
        exec.arg("exec");
        if self.engine == Engine::Podman {
            exec.arg("--no-session");
        }
        let output = exec
            .args([jiji_network::CONTAINER_NAME, "jiji-proxy", command, "list"])
            .output()
            .await
            .map_err(|error| format!("could not list the live proxy routes: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "could not list the live proxy routes: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("could not read the live proxy routes: {error}"))
    }

    async fn apply(
        &self,
        projects: &[InstalledProject],
        report: &mut InstallReport,
    ) -> Result<(), String> {
        let backup = self.rollback_dir();
        create_private_dir(&backup)?;
        let mut journal = Journal {
            host_existed: self.host_unit().exists() && self.host_binary().exists(),
            projects: Vec::new(),
        };
        if journal.host_existed {
            let host_backup = backup.join(HOST_BACKUP);
            create_private_dir(&host_backup)?;
            copy(&self.host_binary(), &host_backup.join("jiji-agent"))?;
            copy(&self.host_unit(), &host_backup.join("unit"))?;
        }
        self.write_journal(&journal)?;

        // The unit goes in before any project agent restarts: from its first pass, an upgraded
        // agent leaves the proxy alone, so it never competes with one that is still old.
        self.install_binary(&self.host_binary())?;
        write_atomic(
            &self.host_unit(),
            systemd::render_host_unit(&self.host_binary(), self.engine).as_bytes(),
        )?;

        for project in projects.iter().filter(|project| self.is_outdated(project)) {
            self.upgrade_project(project, &mut journal).await?;
            report.upgraded.push(format!(
                "{}: {} -> v{}",
                project.config.project_id,
                project.version.as_deref().map_or_else(
                    || "unknown version".to_string(),
                    |found| format!("v{found}")
                ),
                self.version
            ));
        }

        let started = now();
        self.systemctl(&["daemon-reload"]).await?;
        self.systemctl(&["enable", HOST_AGENT_UNIT]).await?;
        let _ = self.systemctl(&["reset-failed", HOST_AGENT_UNIT]).await;
        self.systemctl(&["restart", HOST_AGENT_UNIT]).await?;
        self.wait_for_host_agent(projects, started).await
    }

    async fn upgrade_project(
        &self,
        project: &InstalledProject,
        journal: &mut Journal,
    ) -> Result<(), String> {
        let name = &project.config.project_id;
        let unit = &project.paths.unit_name;
        let unit_path = self.unit_path(&project.paths);
        let backup = self.rollback_dir().join(&project.slug);
        create_private_dir(&backup)?;
        copy(&project.paths.binary_path, &backup.join("jiji-agent"))?;
        copy(&unit_path, &backup.join("unit"))?;
        journal.projects.push(JournalProject {
            project: name.clone(),
            was_active: project.active,
            state_saved: false,
        });
        self.write_journal(journal)?;

        // Before the stop, not after: units from before v0.6.0 take their containers down too.
        write_atomic(
            &unit_path,
            systemd::render_unit(
                &AgentPaths::for_project(name, &self.agent_root),
                name,
                self.engine,
            )
            .as_bytes(),
        )?;
        self.systemctl(&["daemon-reload"]).await?;
        self.systemctl(&["stop", unit]).await?;
        copy_dir(&project.paths.state_dir, &backup.join("state"))?;
        if let Some(entry) = journal.projects.last_mut() {
            entry.state_saved = true;
        }
        self.write_journal(journal)?;

        self.install_binary(&project.paths.binary_path)?;
        if !project.active {
            return Ok(());
        }
        // Clears a start limit left by restarts before this run.
        let _ = self.systemctl(&["reset-failed", unit]).await;
        self.systemctl(&["start", unit]).await?;
        self.wait_for_agent(&project.paths).await.map_err(|error| {
            format!("the upgraded jiji-agent for project {name} did not start: {error}")
        })
    }

    async fn wait_for_agent(&self, paths: &AgentPaths) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + self.agent_timeout;
        loop {
            let error = match Command::new(&paths.binary_path)
                .arg("ping")
                .arg("--socket")
                .arg(&paths.socket_path)
                .output()
                .await
            {
                Ok(output) if output.status.success() => return Ok(()),
                Ok(output) => String::from_utf8_lossy(&output.stderr).trim().to_string(),
                Err(error) => error.to_string(),
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(error);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Waits for a pass that began after `started`, has the proxy running, and has every project
    /// whose agent is running connected. A project that was already down cannot block the host.
    async fn wait_for_host_agent(
        &self,
        projects: &[InstalledProject],
        started: u64,
    ) -> Result<(), String> {
        let required: Vec<&str> = projects
            .iter()
            .filter(|project| project.active)
            .map(|project| project.slug.as_str())
            .collect();
        let deadline = tokio::time::Instant::now() + self.proxy_timeout;
        let restarts_before = self.host_agent_restarts().await;
        loop {
            let problem = match read_status(&self.host_dir) {
                Ok(status) => host_problem(&status, &self.version, &required, started),
                Err(error) => Some(error),
            };
            let Some(problem) = problem else {
                return Ok(());
            };
            let restarts = self.host_agent_restarts().await;
            if restarts.saturating_sub(restarts_before) >= CRASH_LOOP_RESTARTS {
                return Err(format!(
                    "the host agent keeps crashing; see `journalctl -u {HOST_AGENT_UNIT}`"
                ));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "the host agent did not take over jiji-proxy: {problem}"
                ));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Survives a stop, so an earlier failed attempt still counts here.
    async fn host_agent_restarts(&self) -> u32 {
        Command::new(&self.systemctl)
            .args(["show", "--property=NRestarts", "--value", HOST_AGENT_UNIT])
            .output()
            .await
            .ok()
            .and_then(|output| String::from_utf8_lossy(&output.stdout).trim().parse().ok())
            .unwrap_or(0)
    }

    /// Safe to repeat: the journal stays until everything it lists is back in place.
    async fn roll_back(&self) -> Result<(), String> {
        let path = self.journal_path();
        let bytes = std::fs::read(&path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        let journal: Journal = serde_json::from_slice(&bytes)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        let backup = self.rollback_dir();

        // Tolerated: the unit may never have been loaded.
        let _ = self.systemctl(&["stop", HOST_AGENT_UNIT]).await;
        if journal.host_existed {
            let host_backup = backup.join(HOST_BACKUP);
            replace(&host_backup.join("jiji-agent"), &self.host_binary())?;
            replace(&host_backup.join("unit"), &self.host_unit())?;
        } else {
            let _ = self.systemctl(&["disable", HOST_AGENT_UNIT]).await;
            remove_file(&self.host_unit())?;
            remove_file(&self.host_binary())?;
        }
        self.systemctl(&["daemon-reload"]).await?;

        let mut errors = Vec::new();
        for entry in journal.projects.iter().rev() {
            if let Err(error) = self.restore_project(entry).await {
                errors.push(format!("{}: {error}", entry.project));
            }
        }
        if journal.host_existed {
            if let Err(error) = self.systemctl(&["restart", HOST_AGENT_UNIT]).await {
                errors.push(error);
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        remove_dir(&backup)
    }

    async fn restore_project(&self, entry: &JournalProject) -> Result<(), String> {
        let paths = AgentPaths::for_project(&entry.project, &self.agent_root);
        let backup = self.rollback_dir().join(file_name(&paths.project_dir));
        // Stopped under the new unit, which leaves the containers running.
        self.systemctl(&["stop", &paths.unit_name]).await?;
        if entry.state_saved {
            let restored = paths.project_dir.join("state.restored");
            remove_dir(&restored)?;
            copy_dir(&backup.join("state"), &restored)?;
            remove_dir(&paths.state_dir)?;
            std::fs::rename(&restored, &paths.state_dir).map_err(|error| error.to_string())?;
        }
        replace(&backup.join("jiji-agent"), &paths.binary_path)?;
        replace(&backup.join("unit"), &self.unit_path(&paths))?;
        self.systemctl(&["daemon-reload"]).await?;
        if entry.was_active {
            let _ = self.systemctl(&["reset-failed", &paths.unit_name]).await;
            self.systemctl(&["start", &paths.unit_name]).await?;
            self.wait_for_agent(&paths).await?;
        }
        Ok(())
    }

    fn install_binary(&self, destination: &Path) -> Result<(), String> {
        if let Some(parent) = destination.parent() {
            create_private_dir(parent)?;
        }
        replace(&self.binary, destination)
    }

    fn write_journal(&self, journal: &Journal) -> Result<(), String> {
        let bytes = serde_json::to_vec(journal).map_err(|error| error.to_string())?;
        write_atomic(&self.journal_path(), &bytes)
    }

    async fn is_active(&self, unit: &str) -> bool {
        self.systemctl(&["is-active", "--quiet", unit])
            .await
            .is_ok()
    }

    async fn systemctl(&self, args: &[&str]) -> Result<(), String> {
        let output = Command::new(&self.systemctl)
            .args(args)
            .output()
            .await
            .map_err(|error| format!("could not run systemctl: {error}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "systemctl {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }
}

fn host_problem(
    status: &HostStatus,
    version: &str,
    required: &[&str],
    started: u64,
) -> Option<String> {
    if status.version != version || status.pass_started_at() <= started {
        return Some("it has not finished its first pass".to_string());
    }
    if let Some(error) = &status.proxy_error {
        return Some(error.clone());
    }
    required.iter().find_map(|slug| {
        match status.projects.iter().find(|project| project.slug == *slug) {
            Some(project) => project
                .error
                .as_ref()
                .map(|error| format!("{slug}: {error}")),
            None => Some(format!("{slug} is missing from its status")),
        }
    })
}

#[derive(Debug, Deserialize)]
struct LiveRoute {
    host: String,
    path_prefix: Option<String>,
    dns_server: std::net::SocketAddr,
    name: String,
    port: u16,
    #[serde(default)]
    tls: bool,
    #[serde(default)]
    health_check: bool,
}

#[derive(Debug, Deserialize)]
struct LiveTcpRoute {
    listen_port: u16,
    dns_server: std::net::SocketAddr,
    name: String,
    port: u16,
    #[serde(default)]
    health_check: bool,
}

/// Adds this project's live routes that `specs` does not have. The proxy does not report a health
/// check's settings, so a recovered route gets a TCP check until the next deploy.
fn add_unrecorded(
    specs: &mut RouteSpecs,
    config: &MeshConfig,
    http: &[LiveRoute],
    tcp: &[LiveTcpRoute],
) -> bool {
    let before = specs.proxy_routes.len() + specs.tcp_routes.len();
    let flags = |tls: bool, health_check: bool| {
        let mut args = Vec::new();
        if tls {
            args.push("--tls".to_string());
        }
        if health_check {
            args.push("--health-check".to_string());
        }
        args
    };
    for route in http {
        let recorded = specs
            .proxy_routes
            .iter()
            .any(|spec| spec.host == route.host && spec.path_prefix == route.path_prefix);
        if route.dns_server.ip() == config.dns_bind_address && !recorded {
            specs.proxy_routes.push(ProxyRouteSpec {
                host: route.host.clone(),
                path_prefix: route.path_prefix.clone(),
                name: route.name.clone(),
                port: route.port,
                apply_args: flags(route.tls, route.health_check),
            });
        }
    }
    for route in tcp {
        let recorded = specs
            .tcp_routes
            .iter()
            .any(|spec| spec.listen_port == route.listen_port);
        if route.dns_server.ip() == config.dns_bind_address && !recorded {
            specs.tcp_routes.push(TcpRouteSpec {
                listen_port: route.listen_port,
                name: route.name.clone(),
                port: route.port,
                apply_args: flags(false, route.health_check),
            });
        }
    }
    specs.proxy_routes.len() + specs.tcp_routes.len() > before
}

fn read_status(host_dir: &Path) -> Result<HostStatus, String> {
    let path = host_agent::status_path(host_dir);
    let bytes = std::fs::read(&path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("could not read {}: {error}", path.display()))
}

async fn binary_version(binary: &Path) -> Option<String> {
    let output = Command::new(binary).arg("version").output().await.ok()?;
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !version.is_empty()).then_some(version)
}

fn holds_lock(directory: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        path.join("info.json").is_file() || (path.is_dir() && holds_lock(&path))
    })
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn describe(action: &str, path: &Path, error: std::io::Error) -> String {
    format!("could not {action} {}: {error}", path.display())
}

fn create_private_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|error| describe("create", path, error))
}

fn remove_dir(path: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(describe("remove", path, error))
        }
        _ => Ok(()),
    }
}

fn remove_file(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(describe("remove", path, error))
        }
        _ => Ok(()),
    }
}

/// Copies contents and permissions, and reaches the disk before the journal relies on it.
fn copy(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::copy(from, to)
        .and_then(|_| std::fs::File::open(to)?.sync_all())
        .map_err(|error| describe("copy", from, error))
}

/// Swaps `to` in one rename; a running binary cannot be overwritten in place.
fn replace(from: &Path, to: &Path) -> Result<(), String> {
    let staged = staged_path(to);
    copy(from, &staged)?;
    std::fs::rename(&staged, to).map_err(|error| describe("replace", to, error))
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
    let staged = staged_path(path);
    std::fs::write(&staged, contents)
        .and_then(|()| std::fs::File::open(&staged)?.sync_all())
        .and_then(|()| std::fs::rename(&staged, path))
        .map_err(|error| describe("write", path, error))
}

fn staged_path(path: &Path) -> PathBuf {
    path.with_file_name(format!("{}.install", file_name(path)))
}

/// Regular files only: a stopped agent leaves nothing else in its state directory.
fn copy_dir(from: &Path, to: &Path) -> Result<(), String> {
    create_private_dir(to)?;
    let entries = std::fs::read_dir(from).map_err(|error| describe("read", from, error))?;
    for entry in entries {
        let path = entry.map_err(|error| describe("read", from, error))?.path();
        let target = to.join(file_name(&path));
        if path.is_dir() {
            copy_dir(&path, &target)?;
        } else if path.is_file() {
            copy(&path, &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const OLD: &str = "0.7.1";
    const NEW: &str = "0.9.0";

    /// A host whose agents and `systemctl` are scripts that record what happened in files.
    struct FakeHost {
        root: tempfile::TempDir,
    }

    impl FakeHost {
        fn new(projects: &[&str]) -> Self {
            let host = Self {
                root: tempfile::tempdir().unwrap(),
            };
            for directory in ["units", "agents", "run"] {
                std::fs::create_dir_all(host.path(directory)).unwrap();
            }
            let root = host.root.path().display().to_string();
            // `run/{unit}` exists while a unit is active. Starting the host agent writes a status
            // unless `host-broken` exists.
            host.script(
                "systemctl",
                &format!(
                    "echo \"$*\" >> {root}/calls\n\
                     for last; do :; done\n\
                     case \"$1\" in\n\
                     start|restart) touch {root}/run/\"$last\"\n\
                       if [ \"$last\" = {HOST_AGENT_UNIT} ] && [ ! -e {root}/host-broken ]; then\n\
                         cp {root}/good-status.json {root}/host/status.json; fi ;;\n\
                     stop) rm -f {root}/run/\"$last\" ;;\n\
                     show) [ ! -e {root}/crashing ] || {{ echo >> {root}/crashing; wc -l < {root}/crashing; }} ;;\n\
                     is-active) test -e {root}/run/\"$last\" ;;\n\
                     esac"
                ),
            );
            host.agent_binary(&host.path("new-agent"), NEW, "exit 0");
            let mut status = HostStatus {
                version: NEW.into(),
                proxy_version: "1.0.0".into(),
                started_at: u64::MAX,
                updated_at: u64::MAX,
                proxy_error: None,
                projects: Vec::new(),
            };
            for project in projects {
                let paths = host.project(project);
                std::fs::create_dir_all(paths.binary_path.parent().unwrap()).unwrap();
                std::fs::create_dir_all(&paths.state_dir).unwrap();
                std::fs::write(&paths.db_path, "old state").unwrap();
                let mut config = crate::runtime::tests::config();
                config.project_id = project.to_string();
                std::fs::write(
                    &paths.mesh_config_path,
                    serde_json::to_vec(&config).unwrap(),
                )
                .unwrap();
                host.agent_binary(&paths.binary_path, OLD, "exit 0");
                std::fs::write(host.unit(&paths), "old unit").unwrap();
                std::fs::write(host.path("run").join(&paths.unit_name), "").unwrap();
                status.projects.push(crate::host_agent::ProjectStatus {
                    slug: file_name(&paths.project_dir),
                    error: None,
                });
            }
            std::fs::write(
                host.path("good-status.json"),
                serde_json::to_vec(&status).unwrap(),
            )
            .unwrap();
            host
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root.path().join(name)
        }

        fn script(&self, name: &str, body: &str) {
            let path = self.path(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// `ping` migrates the state file the way opening the store with a new binary does.
        fn agent_binary(&self, path: &Path, version: &str, ping: &str) {
            std::fs::write(
                path,
                format!(
                    "#!/bin/sh\ncase \"$1\" in\nversion) echo {version} ;;\n\
                     ping) [ {version} = {OLD} ] || echo migrated > \"$(dirname \"$3\")/state/agent.sqlite3\"\n{ping} ;;\nesac\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn project(&self, project: &str) -> AgentPaths {
            AgentPaths::for_project(project, &self.path("agents"))
        }

        fn unit(&self, paths: &AgentPaths) -> PathBuf {
            self.path("units").join(&paths.unit_name)
        }

        fn install(&self) -> HostInstall {
            HostInstall {
                engine: Engine::Podman,
                binary: self.path("new-agent"),
                version: NEW.into(),
                agent_root: self.path("agents"),
                host_dir: self.path("host"),
                install_lock: self.path("install.lock"),
                unit_dir: self.path("units"),
                systemctl: self.path("systemctl"),
                home: self.path("home"),
                own_project: Some("shop".into()),
                agent_timeout: Duration::from_millis(100),
                proxy_timeout: Duration::from_millis(100),
                lock_timeout: Duration::ZERO,
            }
        }

        async fn assert_untouched(&self, project: &str) {
            let paths = self.project(project);
            assert_eq!(
                binary_version(&paths.binary_path).await.as_deref(),
                Some(OLD)
            );
            assert_eq!(
                std::fs::read_to_string(self.unit(&paths)).unwrap(),
                "old unit"
            );
            assert_eq!(
                std::fs::read_to_string(&paths.db_path).unwrap(),
                "old state"
            );
            assert!(
                self.path("run").join(&paths.unit_name).exists(),
                "{project} is running"
            );
            assert!(!self.path("units").join(HOST_AGENT_UNIT).exists());
            assert!(!self.path("host").join(ROLLBACK_DIR).exists());
        }
    }

    #[tokio::test]
    async fn one_run_upgrades_every_project_and_installs_the_host_agent() {
        let host = FakeHost::new(&["blog", "shop"]);

        let report = host.install().run().await.unwrap();

        assert_eq!(
            report.upgraded,
            ["blog: v0.7.1 -> v0.9.0", "shop: v0.7.1 -> v0.9.0"]
        );
        for project in ["blog", "shop"] {
            let paths = host.project(project);
            assert_eq!(
                binary_version(&paths.binary_path).await.as_deref(),
                Some(NEW)
            );
            assert!(std::fs::read_to_string(host.unit(&paths))
                .unwrap()
                .contains("KillMode=process"));
        }
        assert!(host.path("run").join(HOST_AGENT_UNIT).exists());
        assert!(!host.path("host").join(ROLLBACK_DIR).exists());

        let again = host.install().run().await.unwrap();
        assert!(again.upgraded.is_empty());
    }

    #[tokio::test]
    async fn a_safe_unit_is_loaded_before_the_old_agent_is_stopped() {
        let host = FakeHost::new(&["shop"]);
        host.install().run().await.unwrap();
        let calls = std::fs::read_to_string(host.path("calls")).unwrap();
        let reload = calls.find("daemon-reload").unwrap();
        let stop = calls
            .find(&format!("stop {}", host.project("shop").unit_name))
            .unwrap();
        assert!(reload < stop, "{calls}");
    }

    #[tokio::test]
    async fn an_agent_that_does_not_start_puts_every_project_back() {
        let host = FakeHost::new(&["blog", "shop"]);
        // Only the second project fails, after the first was fully upgraded.
        host.agent_binary(
            &host.path("new-agent"),
            NEW,
            "case \"$3\" in *shop*) echo boom >&2; exit 1 ;; esac",
        );

        let error = host.install().run().await.unwrap_err();

        assert!(error.contains("project shop"), "{error}");
        assert!(error.contains("boom"), "{error}");
        assert!(error.contains("put back as it was"), "{error}");
        host.assert_untouched("blog").await;
        host.assert_untouched("shop").await;
    }

    #[tokio::test]
    async fn a_host_agent_that_cannot_run_the_proxy_puts_every_project_back() {
        let host = FakeHost::new(&["blog", "shop"]);
        std::fs::write(host.path("host-broken"), "").unwrap();

        let error = host.install().run().await.unwrap_err();

        assert!(error.contains("did not take over jiji-proxy"), "{error}");
        host.assert_untouched("blog").await;
        host.assert_untouched("shop").await;
    }

    #[tokio::test]
    async fn a_crashing_host_agent_fails_without_waiting_for_the_timeout() {
        let host = FakeHost::new(&["blog"]);
        std::fs::write(host.path("host-broken"), "").unwrap();
        std::fs::write(host.path("crashing"), "\n\n\n\n\n").unwrap();
        let mut install = host.install();
        install.proxy_timeout = Duration::from_secs(600);

        let error = install.run().await.unwrap_err();

        assert!(error.contains("keeps crashing"), "{error}");
        host.assert_untouched("blog").await;
    }

    #[tokio::test]
    async fn an_interrupted_run_is_undone_before_the_next_one() {
        let host = FakeHost::new(&["blog"]);
        let install = host.install();
        create_private_dir(&install.host_dir).unwrap();
        let projects = install.installed_projects().await.unwrap();
        // Stops where a kill would: upgraded, but the host agent never started.
        create_private_dir(&install.rollback_dir()).unwrap();
        let mut journal = Journal::default();
        install.write_journal(&journal).unwrap();
        install
            .upgrade_project(&projects[0], &mut journal)
            .await
            .unwrap();

        install.roll_back().await.unwrap();

        host.assert_untouched("blog").await;
        assert_eq!(install.run().await.unwrap().upgraded.len(), 1);
    }

    #[tokio::test]
    async fn a_newer_host_agent_is_left_alone() {
        let host = FakeHost::new(&["blog"]);
        std::fs::create_dir_all(host.path("host/bin")).unwrap();
        host.agent_binary(&host.path("host/bin/jiji-agent"), "1.0.0", "exit 0");

        let report = host.install().run().await.unwrap();

        assert!(report.kept_newer);
        assert_eq!(report.version, "1.0.0");
        host.assert_untouched("blog").await;
    }

    #[tokio::test]
    async fn a_running_deploy_in_another_project_blocks_the_upgrade() {
        let host = FakeHost::new(&["blog", "shop"]);
        let lock = host.path("home/.jiji/blog/locks/replica/web.lock");
        std::fs::create_dir_all(&lock).unwrap();
        std::fs::write(lock.join("info.json"), "{}").unwrap();

        let error = host.install().run().await.unwrap_err();

        assert!(error.contains("still running for blog"), "{error}");
        host.assert_untouched("blog").await;
    }

    #[tokio::test]
    async fn a_stopped_project_is_upgraded_but_stays_stopped() {
        let host = FakeHost::new(&["blog", "shop"]);
        let blog = host.project("blog");
        std::fs::remove_file(host.path("run").join(&blog.unit_name)).unwrap();

        host.install().run().await.unwrap();

        assert_eq!(
            binary_version(&blog.binary_path).await.as_deref(),
            Some(NEW)
        );
        assert!(!host.path("run").join(&blog.unit_name).exists());
    }

    #[test]
    fn live_routes_are_recorded_only_for_their_own_project() {
        let config = crate::runtime::tests::config();
        let own = std::net::SocketAddr::new(config.dns_bind_address.into(), 53);
        let route = |host: &str, dns_server| LiveRoute {
            host: host.into(),
            path_prefix: None,
            dns_server,
            name: "demo-web.jiji".into(),
            port: 80,
            tls: true,
            health_check: true,
        };
        let http = [
            route("known.example.com", own),
            route("unsaved.example.com", own),
            route("other.example.com", "192.0.2.9:53".parse().unwrap()),
        ];
        let mut specs = RouteSpecs {
            proxy_routes: vec![ProxyRouteSpec {
                host: "known.example.com".into(),
                path_prefix: None,
                name: "demo-web.jiji".into(),
                port: 80,
                apply_args: vec!["--health-check-path=/up".into()],
            }],
            tcp_routes: vec![],
        };

        assert!(add_unrecorded(&mut specs, &config, &http, &[]));

        assert_eq!(specs.proxy_routes.len(), 2);
        assert_eq!(
            specs.proxy_routes[0].apply_args,
            ["--health-check-path=/up"]
        );
        assert_eq!(specs.proxy_routes[1].host, "unsaved.example.com");
        assert_eq!(
            specs.proxy_routes[1].apply_args,
            ["--tls", "--health-check"]
        );
        assert!(!add_unrecorded(&mut specs, &config, &http, &[]));
    }
}
