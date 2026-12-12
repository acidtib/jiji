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
    pub updated_at: u64,
    /// `None` when the shared proxy container is as it should be.
    #[serde(default)]
    pub proxy_error: Option<String>,
    #[serde(default)]
    pub projects: Vec<ProjectStatus>,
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

async fn reconcile_once(engine: Engine, agent_root: &Path) -> HostStatus {
    let mut status = HostStatus {
        version: env!("CARGO_PKG_VERSION").to_string(),
        proxy_version: jiji_network::PROXY_VERSION.to_string(),
        updated_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        proxy_error: None,
        projects: Vec::new(),
    };
    let (projects, unreadable) = match discover_projects(agent_root) {
        Ok(found) => found,
        Err(error) => {
            status.proxy_error = Some(error);
            return status;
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
        sort_projects(&mut status);
        return status;
    }

    let configs: Vec<&MeshConfig> = ready.iter().map(|project| &project.config).collect();
    match proxy_bringup::ensure_container(engine, &configs).await {
        Ok(ProxyContainer::Ready) => {}
        Ok(ProxyContainer::Busy) => {
            status.proxy_error = Some("another process is replacing jiji-proxy".to_string());
        }
        Ok(ProxyContainer::Conflict(error)) | Err(error) => status.proxy_error = Some(error),
    }
    let configs: Vec<MeshConfig> = ready.iter().map(|project| project.config.clone()).collect();
    // Continues after a proxy error: a proxy that is running but not as wanted still serves.
    for project in ready {
        let error = connect_project(engine, &project).await.err();
        status.projects.push(ProjectStatus {
            slug: project.slug,
            error,
        });
    }
    // After the loop: attaching a project's network can move the proxy's default route.
    let configs: Vec<&MeshConfig> = configs.iter().collect();
    if let Err(error) = proxy_bringup::apply_http_ingress(engine, &configs).await {
        status.proxy_error.get_or_insert(error);
    }
    sort_projects(&mut status);
    status
}

fn sort_projects(status: &mut HostStatus) {
    status.projects.sort_by(|a, b| a.slug.cmp(&b.slug));
}

async fn connect_project(engine: Engine, project: &HostProject) -> Result<(), String> {
    proxy_bringup::connect_project(engine, &project.config, &project.routes.tcp_routes).await?;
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
    }
}
