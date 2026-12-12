use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use jiji_config::Config;

use crate::secret_source::{self, LoadedSecrets};
use crate::{env_resolution, ssh_adapter};

fn resolve_server_host_references(
    config: &mut Config,
    loaded: &LoadedSecrets,
    allow_host_env: bool,
) -> anyhow::Result<()> {
    for (name, server) in &mut config.servers {
        if !env_resolution::is_bare_all_caps_name(&server.host) {
            continue;
        }
        let reference = server.host.clone();
        let host = env_resolution::resolve_secret_name(&reference, &loaded.values, allow_host_env)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Server host variable '{reference}' for `servers.{name}.host` was not found. Add it to {} or pass --host-env.",
                    loaded.source.location()
                )
            })?;
        if host.trim().is_empty() {
            anyhow::bail!("Server host variable '{reference}' for `servers.{name}.host` is empty");
        }
        server.host = host;
    }
    Ok(())
}

/// Resolved values reach remote shell commands, so only hostname characters may pass.
fn is_hostname(value: &str) -> bool {
    let name = value.strip_prefix("*.").unwrap_or(value);
    name.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    })
}

/// Services matching `filter`, plus the `network_mode: service:` dependents that cascade with
/// them. No filter selects every service.
fn route_services(config: &Config, filter: Option<&str>) -> BTreeSet<String> {
    let patterns: Vec<&str> = filter
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .collect();
    let matches = |name: &str| {
        patterns.is_empty()
            || patterns
                .iter()
                .any(|pattern| jiji_core::matches_pattern(name, pattern))
    };
    config
        .services
        .iter()
        .filter(|(name, service)| {
            matches(name) || service.network_mode_dependency().is_some_and(matches)
        })
        .map(|(name, _)| name.clone())
        .collect()
}

fn resolve_proxy_host_references(
    config: &mut Config,
    loaded: &LoadedSecrets,
    allow_host_env: bool,
    selected: &BTreeSet<String>,
) -> anyhow::Result<()> {
    let mut problems = BTreeSet::new();
    for (service_name, service) in &mut config.services {
        if !selected.contains(service_name) {
            continue;
        }
        let Some(proxy) = &mut service.proxy else {
            continue;
        };
        for host in proxy.all_hosts_mut() {
            if !env_resolution::is_bare_all_caps_name(host) {
                continue;
            }
            match env_resolution::resolve_secret_name(host, &loaded.values, allow_host_env) {
                Some(value) if value.trim().is_empty() => {
                    problems.insert(format!("'{host}' (service '{service_name}') is empty"));
                }
                // jiji-proxy stores hosts in lowercase and the CLI compares them exactly.
                Some(value) if is_hostname(value.trim()) => {
                    *host = value.trim().to_ascii_lowercase();
                }
                Some(_) => {
                    problems.insert(format!(
                        "'{host}' (service '{service_name}') is not a single hostname like api.example.com, without a scheme, port, or path"
                    ));
                }
                None => {
                    problems.insert(format!("'{host}' (service '{service_name}') was not found"));
                }
            }
        }
    }
    if !problems.is_empty() {
        anyhow::bail!(
            "Could not resolve proxy host variable(s): {}. Set each one in {} or pass --host-env. If you meant a literal hostname, write it in lowercase.",
            problems.into_iter().collect::<Vec<_>>().join(", "),
            loaded.source.location()
        );
    }
    Ok(())
}

/// Leaves `proxy` hosts unresolved, so commands that never touch routes do not need them set.
pub async fn load_config_for_ssh(
    environment: Option<&str>,
    explicit_path: Option<&Path>,
    start: &Path,
) -> anyhow::Result<(Config, PathBuf)> {
    load(environment, explicit_path, start, None).await
}

/// For commands that write or remove proxy routes. `services` is the `-S` filter; pass `None`
/// when the command writes a host's whole route list.
pub async fn load_config_for_routes(
    environment: Option<&str>,
    explicit_path: Option<&Path>,
    start: &Path,
    services: Option<&str>,
) -> anyhow::Result<(Config, PathBuf)> {
    load(environment, explicit_path, start, Some(services)).await
}

async fn load(
    environment: Option<&str>,
    explicit_path: Option<&Path>,
    start: &Path,
    route_filter: Option<Option<&str>>,
) -> anyhow::Result<(Config, PathBuf)> {
    let (mut config, path) = jiji_config::load_config(environment, explicit_path, start)?;
    if !jiji_config::validate_config(&config).valid {
        return Ok((config, path));
    }
    let project_root = env_resolution::project_root_from_config_path(&path);
    let route_services =
        route_filter.map_or_else(BTreeSet::new, |filter| route_services(&config, filter));
    let secrets = secret_source::SecretValues::open(&project_root, environment, &config)?;
    let loaded = secrets
        .get(
            secret_source::references_host_secret(&config)
                || secret_source::references_ssh_key_secret(&config)
                || secret_source::references_proxy_host_secret(&config, &route_services),
        )
        .await?;
    let allow_host_env = crate::ssh_host_env_enabled();
    resolve_server_host_references(&mut config, &loaded, allow_host_env)?;
    ssh_adapter::resolve_key_references(&mut config, &loaded, allow_host_env).await?;
    resolve_proxy_host_references(&mut config, &loaded, allow_host_env, &route_services)?;
    Ok((config, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolves_ssh_key_paths_from_the_project_env_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().join(".jiji");
        std::fs::create_dir(&config_dir).expect("create config dir");
        let config_path = config_dir.join("deploy.yml");
        std::fs::write(
            &config_path,
            r#"
project: demo
builder: { engine: podman }
servers:
  app: { host: app.example.com }
services: {}
ssh:
  user: deploy
  keys: [SSH_KEY_PATH]
"#,
        )
        .expect("write config");
        std::fs::write(dir.path().join(".env"), "SSH_KEY_PATH=/tmp/deploy-key\n")
            .expect("write env");

        let (config, _) = load_config_for_ssh(None, Some(&config_path), dir.path())
            .await
            .expect("load");

        assert_eq!(
            config.ssh.unwrap().keys.unwrap(),
            ["/tmp/deploy-key".to_string()]
        );
    }

    #[tokio::test]
    async fn resolves_server_hosts_from_the_project_env_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().join(".jiji");
        std::fs::create_dir(&config_dir).expect("create config dir");
        let config_path = config_dir.join("deploy.production.yml");
        std::fs::write(
            &config_path,
            r#"
project: demo
builder: { engine: podman }
servers:
  app: { host: SERVER_IP }
services: {}
ssh: { user: root }
"#,
        )
        .expect("write config");
        std::fs::write(dir.path().join(".env.production"), "SERVER_IP=192.0.2.10\n")
            .expect("write env");

        let (config, _) = load_config_for_ssh(Some("production"), Some(&config_path), dir.path())
            .await
            .expect("load");

        assert_eq!(config.servers["app"].host, "192.0.2.10");
    }

    fn write_proxy_project(env: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().join(".jiji");
        std::fs::create_dir(&config_dir).expect("create config dir");
        let config_path = config_dir.join("deploy.yml");
        std::fs::write(
            &config_path,
            r#"
project: demo
builder: { engine: podman }
servers:
  app: { host: 192.0.2.10 }
services:
  api:
    image: example/api
    servers: [app]
    proxy: { port: 3000, ssl: true, hosts: [DOMAIN_API, www.example.com] }
  files:
    image: example/files
    servers: [app]
    proxy:
      targets:
        - { port: 3900, hosts: [DOMAIN_FILES] }
ssh: { user: root }
"#,
        )
        .expect("write config");
        std::fs::write(dir.path().join(".env"), env).expect("write env");
        (dir, config_path)
    }

    #[tokio::test]
    async fn resolves_proxy_hosts_for_route_commands() {
        let (dir, config_path) =
            write_proxy_project("DOMAIN_API=api.example.com\nDOMAIN_FILES=files.example.com\n");

        let (config, _) = load_config_for_routes(None, Some(&config_path), dir.path(), None)
            .await
            .expect("load");

        let mut hosts: Vec<String> = crate::proxy_teardown::compute_route_candidates(&config)
            .into_iter()
            .map(|(host, _)| host)
            .collect();
        hosts.sort();
        assert_eq!(
            hosts,
            ["api.example.com", "files.example.com", "www.example.com"]
        );
    }

    #[tokio::test]
    async fn unresolved_proxy_hosts_are_all_reported() {
        let (dir, config_path) = write_proxy_project("DOMAIN_FILES=\n");

        let error = load_config_for_routes(None, Some(&config_path), dir.path(), None)
            .await
            .expect_err("unresolved proxy hosts must fail")
            .to_string();

        assert!(
            error.contains("'DOMAIN_API' (service 'api') was not found"),
            "{error}"
        );
        assert!(
            error.contains("'DOMAIN_FILES' (service 'files') is empty"),
            "{error}"
        );
        assert!(error.contains("--host-env"), "{error}");
    }

    #[tokio::test]
    async fn commands_without_routes_do_not_need_proxy_host_variables() {
        let (dir, config_path) = write_proxy_project("");

        load_config_for_ssh(None, Some(&config_path), dir.path())
            .await
            .expect("load");
    }

    #[tokio::test]
    async fn a_service_filter_only_needs_its_own_proxy_hosts() {
        let (dir, config_path) = write_proxy_project("DOMAIN_FILES=Files.Example.com\n");

        let (config, _) =
            load_config_for_routes(None, Some(&config_path), dir.path(), Some("files"))
                .await
                .expect("load");

        let hosts: Vec<&String> = config.services["files"]
            .proxy
            .iter()
            .flat_map(|proxy| proxy.all_hosts())
            .collect();
        assert_eq!(hosts, ["files.example.com"]);
    }

    #[test]
    fn only_bare_hostnames_are_accepted() {
        for valid in ["api.example.com", "*.example.com", "nas", "192.0.2.1"] {
            assert!(is_hostname(valid), "{valid}");
        }
        for invalid in [
            "https://api.example.com",
            "api.example.com:8080",
            "api.example.com/path",
            "a.example.com,b.example.com",
            "a.example.com;reboot",
            "$(reboot)",
            "a.example.com b",
            "-x.example.com",
            "a..example.com",
            "../../etc/x",
        ] {
            assert!(!is_hostname(invalid), "{invalid}");
        }
    }

    #[tokio::test]
    async fn a_resolved_wildcard_host_is_still_validated() {
        let (dir, config_path) =
            write_proxy_project("DOMAIN_API=*.example.com\nDOMAIN_FILES=files.example.com\n");

        let (config, _) = load_config_for_routes(None, Some(&config_path), dir.path(), None)
            .await
            .expect("load");

        let validation = jiji_config::validate_config(&config);
        assert!(validation
            .errors
            .iter()
            .any(|error| error.code == "PROXY_WILDCARD_REQUIRES_STATIC_CERT"));
    }

    #[tokio::test]
    async fn missing_server_host_reference_is_actionable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().join(".jiji");
        std::fs::create_dir(&config_dir).expect("create config dir");
        let config_path = config_dir.join("deploy.yml");
        std::fs::write(
            &config_path,
            r#"
project: demo
builder: { engine: podman }
servers:
  app: { host: SERVER_IP }
services: {}
ssh: { user: root }
"#,
        )
        .expect("write config");

        let error = load_config_for_ssh(None, Some(&config_path), dir.path())
            .await
            .expect_err("missing host variable must fail");

        assert!(error
            .to_string()
            .contains("Server host variable 'SERVER_IP' for `servers.app.host` was not found"));
    }
}
