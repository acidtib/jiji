//! The CLI's side of the host agent, which owns the shared jiji-proxy on every host that has been
//! set up or upgraded by this release or a later one.

use std::path::{Path, PathBuf};
use std::time::Duration;

use jiji_agent::host_agent::{HostStatus, HOST_AGENT_DIR, HOST_AGENT_UNIT, HOST_AGENT_UNIT_PATH};
use jiji_agent::host_install::InstallReport;
use jiji_config::ContainerEngine;
use jiji_ssh::{SshSession, StreamChunk};

use crate::agent_distribution::{self, AgentBinarySource};
use crate::agent_install;

/// Longer than the host-side limits for every project's agent and the proxy together.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(1800);
/// A healthy host agent writes its status every few seconds.
const STATUS_MAX_AGE_SECS: u64 = 30;
const READY_TIMEOUT: Duration = Duration::from_secs(120);

pub fn binary_path() -> PathBuf {
    Path::new(HOST_AGENT_DIR).join("bin").join("jiji-agent")
}

fn staged_path() -> PathBuf {
    Path::new(HOST_AGENT_DIR).join("staged").join("jiji-agent")
}

/// Upgrades every older project agent on the host, `project`'s own included, then installs the
/// host agent or brings it up to date. A failure leaves the host as it was.
pub async fn install(
    session: &SshSession,
    engine: ContainerEngine,
    project: &str,
    source: &AgentBinarySource,
) -> anyhow::Result<InstallReport> {
    let binary = stage(session, source).await?;
    let command = format!(
        "{binary} host-install --engine {engine} --project {project}; \
         status=$?; rm -f {}; exit $status",
        staged_path().display()
    );
    let mut output = session
        .execute_streaming_with_timeout(&command, INSTALL_TIMEOUT)
        .await?;
    let (mut stdout, mut stderr, mut success) = (Vec::new(), Vec::new(), false);
    while let Some(chunk) = output.recv().await {
        match chunk? {
            StreamChunk::Stdout(bytes) => stdout.extend(bytes),
            StreamChunk::Stderr(bytes) => stderr.extend(bytes),
            StreamChunk::Exit(code) => success = code == 0,
        }
    }
    if !success {
        let stderr = String::from_utf8_lossy(&stderr);
        anyhow::bail!(
            "Could not hand jiji-proxy to the host agent on {}: {}",
            session.host(),
            stderr.trim().trim_start_matches("Error: ")
        );
    }
    let stdout = String::from_utf8_lossy(&stdout);
    let report = stdout.lines().last().unwrap_or_default();
    serde_json::from_str(report).map_err(|error| {
        anyhow::anyhow!(
            "Could not read the host agent install result from {}: {error}. Run `jiji server upgrade` to retry.",
            session.host()
        )
    })
}

/// Puts the binary on the host and returns the path to run it from: the installed one when it is
/// already the same build.
async fn stage(session: &SshSession, source: &AgentBinarySource) -> anyhow::Result<String> {
    let (installed, staged) = (binary_path(), staged_path());
    match source {
        AgentBinarySource::Local(path) => {
            let binary = tokio::fs::read(path)
                .await
                .map_err(|error| anyhow::anyhow!("could not read {}: {error}", path.display()))?;
            let remote = agent_install::remote_sha256(session, &installed).await?;
            if remote.as_deref() == Some(agent_install::hex_sha256(&binary).as_str()) {
                return Ok(installed.display().to_string());
            }
            agent_install::write_remote_bytes(session, "0755", &staged, &binary).await?;
            agent_install::run_required(
                session,
                &format!(
                    "{}jiji_agent_self_test {staged} || {{ rm -f {staged}; exit 1; }}",
                    agent_install::SELF_TEST_FUNCTION,
                    staged = staged.display()
                ),
                "run the new jiji agent binary",
            )
            .await?;
            Ok(staged.display().to_string())
        }
        AgentBinarySource::Managed(download) => {
            let result = session
                .execute(&agent_distribution::remote_download_script(
                    &download.base_url,
                    &download.version,
                    &installed,
                    &staged,
                ))
                .await?;
            if !result.success {
                anyhow::bail!(
                    "could not download the jiji agent from the release: {}",
                    result.stderr.trim()
                );
            }
            result
                .stdout
                .lines()
                .last()
                .map(|line| line.trim().to_string())
                .filter(|path| !path.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "The jiji agent download on {} did not finish. Retry the command.",
                        session.host()
                    )
                })
        }
    }
}

/// Waits for the host agent to connect `project`, on a host where `install` has just run.
pub async fn wait_ready(
    session: &SshSession,
    engine: ContainerEngine,
    project: &str,
) -> anyhow::Result<()> {
    if !ensure_ready(session, engine, project, false).await? {
        anyhow::bail!(
            "The host agent is not installed on {}. Run `jiji server upgrade`.",
            session.host()
        );
    }
    crate::proxy_routes::check_version(session, engine, session.host()).await
}

struct Reading {
    host_time: u64,
    status: Option<HostStatus>,
}

/// `None` when the host has no host agent.
async fn read(session: &SshSession) -> anyhow::Result<Option<Reading>> {
    let result = session
        .execute(&format!(
            "if [ -f {HOST_AGENT_UNIT_PATH} ]; then date +%s; cat {HOST_AGENT_DIR}/status.json 2>/dev/null || true; fi"
        ))
        .await?;
    if !result.success {
        anyhow::bail!(
            "Could not check for the host agent on {}: {}. Fix the host error and retry the command.",
            session.host(),
            result.stderr.trim()
        );
    }
    Ok(parse(&result.stdout))
}

fn parse(output: &str) -> Option<Reading> {
    let (time, status) = output.split_once('\n')?;
    Some(Reading {
        host_time: time.trim().parse().ok()?,
        status: serde_json::from_str(status.trim()).ok(),
    })
}

/// Why this project cannot use the proxy yet. `after` requires a pass that began later than that.
fn problem(reading: &Reading, slug: &str, after: Option<u64>) -> Option<String> {
    let Some(status) = &reading.status else {
        return Some("the host agent has not written a status yet".to_string());
    };
    let oldest = after.map_or(
        reading.host_time.saturating_sub(STATUS_MAX_AGE_SECS),
        |after| after + 1,
    );
    if status.updated_at < oldest {
        return Some("the host agent has not finished a recent pass".to_string());
    }
    if let Some(error) = &status.proxy_error {
        return Some(error.clone());
    }
    match status.projects.iter().find(|project| project.slug == slug) {
        Some(project) => project.error.clone(),
        None => Some("the host agent has not found this project yet".to_string()),
    }
}

/// Waits until the host agent reports the proxy running and connected to `project`. With `restart`,
/// removes the container first and lets the host agent rebuild it. Returns `false` when the host
/// has no host agent, in which case nothing was done.
pub async fn ensure_ready(
    session: &SshSession,
    engine: ContainerEngine,
    project: &str,
    restart: bool,
) -> anyhow::Result<bool> {
    let Some(mut reading) = read(session).await? else {
        return Ok(false);
    };
    let after = if restart {
        let result = session
            .execute(&crate::proxy::under_host_lease(
                &jiji_network::render_remove_command(crate::proxy::engine_kind(engine)),
            ))
            .await?;
        if !result.success && !jiji_network::is_missing_container_error(&result.stderr) {
            anyhow::bail!(
                "Could not restart jiji-proxy on {}: {}. Fix the host error and retry the command.",
                session.host(),
                result.stderr.trim()
            );
        }
        read(session).await?.map(|reading| reading.host_time)
    } else {
        None
    };
    let slug = jiji_network::systemd_unit_slug(project);
    let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
    loop {
        let Some(problem) = problem(&reading, &slug, after) else {
            return Ok(true);
        };
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!(
                "jiji-proxy is not ready on {}: {problem}. Check `journalctl -u {HOST_AGENT_UNIT}` on that host, then retry the command.",
                session.host()
            );
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        reading = read(session).await?.ok_or_else(|| {
            anyhow::anyhow!(
                "The host agent was removed from {} while waiting for it. Run `jiji server upgrade`.",
                session.host()
            )
        })?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiji_agent::host_agent::ProjectStatus;

    fn reading(updated_at: u64, proxy_error: Option<&str>, project_error: Option<&str>) -> Reading {
        Reading {
            host_time: 1000,
            status: Some(HostStatus {
                version: "0.8.0".into(),
                proxy_version: "0.7.0".into(),
                updated_at,
                proxy_error: proxy_error.map(str::to_string),
                projects: vec![ProjectStatus {
                    slug: "shop-1".into(),
                    error: project_error.map(str::to_string),
                }],
            }),
        }
    }

    #[test]
    fn a_host_without_the_unit_prints_nothing() {
        assert!(parse("").is_none());
        assert!(parse("1000\n").is_some_and(|reading| reading.status.is_none()));
    }

    #[test]
    fn ready_needs_a_recent_pass_without_errors_for_this_project() {
        assert_eq!(problem(&reading(995, None, None), "shop-1", None), None);
        assert!(problem(&reading(900, None, None), "shop-1", None).is_some());
        assert!(problem(&reading(995, None, None), "blog-2", None).is_some());
        assert_eq!(
            problem(&reading(995, Some("pull failed"), None), "shop-1", None).as_deref(),
            Some("pull failed")
        );
        assert_eq!(
            problem(&reading(995, None, Some("no bridge")), "shop-1", None).as_deref(),
            Some("no bridge")
        );
    }

    #[test]
    fn after_a_restart_an_earlier_pass_does_not_count() {
        assert!(problem(&reading(995, None, None), "shop-1", Some(995)).is_some());
        assert_eq!(
            problem(&reading(996, None, None), "shop-1", Some(995)),
            None
        );
    }
}
