//! The host agent: one per host, the only process that manages what every project on the host
//! shares (the jiji-proxy container, its ingress rules, and its routes). It reads what each
//! project's agent already keeps under `/etc/jiji/agent/{slug}` and writes nothing there.
//!
//! A project counts as present while its directory exists. A project this agent cannot read is
//! reported and left as it is; its live routes are never removed.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::engine::Engine;
use crate::local_reconcile;
use crate::paths::PROXY_ROUTES_FILE;
use crate::proxy_bringup::{self, ProxyContainer};
use crate::runtime::{MeshConfig, RouteSpecs};

pub const HOST_AGENT_DIR: &str = "/etc/jiji/host";
pub const HOST_AGENT_UNIT: &str = "jiji-host-agent.service";
pub const HOST_AGENT_UNIT_PATH: &str = "/etc/systemd/system/jiji-host-agent.service";
const STATUS_FILE: &str = "status.json";

pub fn status_path(host_dir: &Path) -> PathBuf {
    host_dir.join(STATUS_FILE)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostStatus {
    pub version: String,
    pub proxy_version: String,
    /// When the reconcile pass began (unix seconds). Used to confirm a pass started after a
    /// restart or container removal.
    #[serde(default)]
    pub started_at: u64,
    /// When the reconcile pass finished (unix seconds). Used for status freshness checks.
    pub updated_at: u64,
    /// `None` when the shared proxy container is as it should be.
    #[serde(default)]
    pub proxy_error: Option<String>,
    #[serde(default)]
    pub projects: Vec<ProjectStatus>,
}

impl HostStatus {
    /// Start timestamp for ordering checks, falling back to `updated_at` for older status files.
    pub fn pass_started_at(&self) -> u64 {
        if self.started_at > 0 {
            self.started_at
        } else {
            self.updated_at
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectStatus {
    /// The project's directory name under the agent root.
    pub slug: String,
    #[serde(default)]
    pub error: Option<String>,
}

struct HostProject {
    slug: String,
    config: MeshConfig,
    routes: RouteSpecs,
}

/// Every project directory under `agent_root`, in name order. A directory without a mesh config
/// belongs to a project whose setup has not finished, and is skipped.
fn discover_projects(agent_root: &Path) -> Result<(Vec<HostProject>, Vec<ProjectStatus>), String> {
    let entries = match std::fs::read_dir(agent_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new()))
        }
        Err(error) => return Err(format!("could not read {}: {error}", agent_root.display())),
    };
    let mut directories = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| format!("could not read {}: {error}", agent_root.display()))?
            .path();
        if path.join("mesh.json").is_file() {
            directories.push(path);
        }
    }
    directories.sort();

    let mut projects = Vec::new();
    let mut unreadable = Vec::new();
    for directory in directories {
        let slug = directory
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        match load_project(&directory) {
            Ok((config, routes)) => projects.push(HostProject {
                slug,
                config,
                routes,
            }),
            Err(error) => unreadable.push(ProjectStatus {
                slug,
                error: Some(error),
            }),
        }
    }
    Ok((projects, unreadable))
}

fn load_project(directory: &Path) -> Result<(MeshConfig, RouteSpecs), String> {
    let mesh_path = directory.join("mesh.json");
    let describe = |error: String| format!("could not read {}: {error}", mesh_path.display());
    let bytes = std::fs::read(&mesh_path).map_err(|error| describe(error.to_string()))?;
    let config: MeshConfig =
        serde_json::from_slice(&bytes).map_err(|error| describe(error.to_string()))?;
    config
        .validate(&config.project_id)
        .map_err(|error| describe(error.to_string()))?;
    let routes = local_reconcile::load_route_specs(&directory.join(PROXY_ROUTES_FILE), &config)?;
    Ok((config, routes))
}

pub async fn run_loop(engine: Engine, agent_root: PathBuf, host_dir: PathBuf, interval: Duration) {
    loop {
        let status = reconcile_once(engine, &agent_root).await;
        if let Some(error) = &status.proxy_error {
            tracing::warn!(%error, "shared proxy could not be reconciled");
        }
        for project in &status.projects {
            if let Some(error) = &project.error {
                tracing::warn!(project = %project.slug, %error, "project could not be connected to the shared proxy");
            }
        }
        if let Err(error) = write_status(&host_dir, &status) {
            tracing::warn!(%error, "host agent status could not be written");
        }
        tokio::time::sleep(interval).await;
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn reconcile_once(engine: Engine, agent_root: &Path) -> HostStatus {
    let started_at = now_secs();
    let mut status = HostStatus {
        version: env!("CARGO_PKG_VERSION").to_string(),
        proxy_version: jiji_network::PROXY_VERSION.to_string(),
        started_at,
        updated_at: started_at,
        proxy_error: None,
        projects: Vec::new(),
    };
    reconcile_body(engine, agent_root, &mut status).await;
    sort_projects(&mut status);
    status.updated_at = now_secs();
    status
}

async fn reconcile_body(engine: Engine, agent_root: &Path, status: &mut HostStatus) {
    let (projects, unreadable) = match discover_projects(agent_root) {
        Ok(found) => found,
        Err(error) => {
            status.proxy_error = Some(error);
            return;
        }
    };
    status.projects = unreadable;

    // The container is created on one project's bridge, and that bridge may not exist yet: each
    // project's own agent creates it, and at boot they all start together.
    let mut ready = Vec::new();
    for project in projects {
        let network = &project.config.local_runtime.bridge_network;
        match proxy_bringup::network_exists(engine, network).await {
            Ok(true) => ready.push(project),
            Ok(false) => status.projects.push(ProjectStatus {
                slug: project.slug,
                error: Some(format!(
                    "network {network} does not exist yet; this project's jiji-agent creates it"
                )),
            }),
            Err(error) => status.projects.push(ProjectStatus {
                slug: project.slug,
                error: Some(error),
            }),
        }
    }
    if ready.is_empty() {
        return;
    }

    let configs: Vec<&MeshConfig> = ready.iter().map(|project| &project.config).collect();
    match proxy_bringup::ensure_container(engine, &configs).await {
        Ok(ProxyContainer::Ready) => {}
        Ok(ProxyContainer::Busy) => {
            status.proxy_error = Some("another process is replacing jiji-proxy".to_string());
        }
        Ok(ProxyContainer::Conflict(error)) | Err(error) => status.proxy_error = Some(error),
    }

    // Attach every project network first so jiji-proxy's default route settles before writing
    // any HTTP or TCP ingress rule.
    let mut attached = Vec::new();
    for project in ready {
        match proxy_bringup::attach_project(engine, &project.config).await {
            Ok(()) => attached.push(project),
            Err(error) => status.projects.push(ProjectStatus {
                slug: project.slug,
                error: Some(error),
            }),
        }
    }
    if attached.is_empty() {
        return;
    }

    let (pid, address) = match proxy_bringup::proxy_ingress_target(engine).await {
        Ok(target) => target,
        Err(error) => {
            status.proxy_error.get_or_insert(error.clone());
            for project in attached {
                status.projects.push(ProjectStatus {
                    slug: project.slug,
                    error: Some(error.clone()),
                });
            }
            return;
        }
    };

    for project in &attached {
        let error = apply_project_ingress_and_routes(engine, project, pid, address)
            .await
            .err();
        status.projects.push(ProjectStatus {
            slug: project.slug.clone(),
            error,
        });
    }

    let attached_configs: Vec<&MeshConfig> =
        attached.iter().map(|project| &project.config).collect();
    if let Err(error) = proxy_bringup::apply_http_ingress(engine, address, &attached_configs).await
    {
        status.proxy_error.get_or_insert(error);
    }
}

fn sort_projects(status: &mut HostStatus) {
    status.projects.sort_by(|a, b| a.slug.cmp(&b.slug));
}

async fn apply_project_ingress_and_routes(
    engine: Engine,
    project: &HostProject,
    pid: u32,
    address: std::net::Ipv4Addr,
) -> Result<(), String> {
    proxy_bringup::apply_project_ingress(
        engine,
        &project.config,
        &project.routes.tcp_routes,
        pid,
        address,
    )
    .await?;
    local_reconcile::reconcile_proxy_routes(engine, &project.config, &project.routes.proxy_routes)
        .await?;
    local_reconcile::reconcile_tcp_routes(engine, &project.config, &project.routes.tcp_routes).await
}

fn write_status(host_dir: &Path, status: &HostStatus) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(host_dir)?;
        let path = status_path(host_dir);
        let staged = path.with_extension("json.tmp");
        std::fs::write(&staged, serde_json::to_vec(status)?)?;
        std::fs::rename(&staged, &path)
    };
    write().map_err(|error| format!("could not write {}: {error}", host_dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_project(root: &Path, slug: &str, mesh: &str) {
        let directory = root.join(slug);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("mesh.json"), mesh).unwrap();
    }

    fn mesh_json(project: &str) -> String {
        let mut config = crate::runtime::tests::config();
        config.project_id = project.to_string();
        serde_json::to_string(&config).unwrap()
    }

    #[test]
    fn a_project_that_cannot_be_read_does_not_hide_the_others() {
        let root = tempfile::tempdir().unwrap();
        write_project(root.path(), "shop-2", &mesh_json("shop"));
        write_project(root.path(), "blog-1", &mesh_json("blog"));
        write_project(root.path(), "broken-3", "not json");
        std::fs::create_dir(root.path().join("unfinished-4")).unwrap();

        let (projects, unreadable) = discover_projects(root.path()).unwrap();

        let slugs: Vec<&str> = projects.iter().map(|p| p.slug.as_str()).collect();
        assert_eq!(slugs, ["blog-1", "shop-2"]);
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].slug, "broken-3");
        assert!(unreadable[0].error.as_ref().unwrap().contains("mesh.json"));
    }

    #[test]
    fn a_host_with_no_projects_is_not_an_error() {
        let root = tempfile::tempdir().unwrap();
        let (projects, unreadable) = discover_projects(&root.path().join("missing")).unwrap();
        assert!(projects.is_empty());
        assert!(unreadable.is_empty());
    }

    #[test]
    fn a_project_file_with_fields_from_a_newer_release_still_loads() {
        let root = tempfile::tempdir().unwrap();
        let mut mesh: serde_json::Value = serde_json::from_str(&mesh_json("shop")).unwrap();
        mesh["added_later"] = serde_json::json!({ "key": "value" });
        write_project(root.path(), "shop-1", &mesh.to_string());

        let (projects, unreadable) = discover_projects(root.path()).unwrap();
        assert_eq!(projects.len(), 1);
        assert!(unreadable.is_empty());
    }

    #[test]
    fn status_round_trips_through_its_file() {
        let directory = tempfile::tempdir().unwrap();
        let status = HostStatus {
            version: "1.2.3".into(),
            proxy_version: "0.7.0".into(),
            started_at: 8,
            updated_at: 10,
            proxy_error: None,
            projects: vec![ProjectStatus {
                slug: "shop-1".into(),
                error: Some("network missing".into()),
            }],
        };
        write_status(directory.path(), &status).unwrap();
        let bytes = std::fs::read(status_path(directory.path())).unwrap();
        assert_eq!(
            serde_json::from_slice::<HostStatus>(&bytes).unwrap(),
            status
        );
        assert_eq!(status.pass_started_at(), 8);
    }

    #[test]
    fn pass_started_at_falls_back_to_updated_at_for_older_status_files() {
        let json = r#"{"version":"0.8.0","proxy_version":"0.7.0","updated_at":42}"#;
        let status: HostStatus = serde_json::from_str(json).unwrap();
        assert_eq!(status.started_at, 0);
        assert_eq!(status.pass_started_at(), 42);
    }
}
