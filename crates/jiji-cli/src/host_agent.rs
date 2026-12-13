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
         jiji_install_status=$?; rm -f {}; exit $jiji_install_status",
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
    unit_state: String,
    status: Option<HostStatus>,
}

impl Reading {
    fn is_active(&self) -> bool {
        self.unit_state == "active"
    }
}

/// Summary of the host agent's live state for `server upgrade`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAgentInfo {
    pub active: bool,
    pub version: Option<String>,
}

/// Returns `None` when `jiji-host-agent.service` is not installed on the host.
pub async fn inspect(session: &SshSession) -> anyhow::Result<Option<HostAgentInfo>> {
    let Some(reading) = read(session).await? else {
        return Ok(None);
    };
    Ok(Some(HostAgentInfo {
        active: reading.is_active(),
        version: reading.status.map(|status| status.version),
    }))
}

/// Warnings from `jiji-host-agent.service` and its last status file, for `network diagnostics`.
/// Returns empty when the host has not moved to the host agent yet.
pub async fn diagnose(session: &SshSession, project: &str) -> Vec<String> {
    let reading = match read(session).await {
        Ok(Some(reading)) => reading,
        Ok(None) => return Vec::new(),
        Err(error) => return vec![error.to_string()],
    };
    diagnose_reading(&reading, &jiji_network::systemd_unit_slug(project))
}

fn diagnose_reading(reading: &Reading, slug: &str) -> Vec<String> {
    if !reading.is_active() {
        return vec![format!(
            "{HOST_AGENT_UNIT} is not running ({}). Check `journalctl -u {HOST_AGENT_UNIT}` or run \
             `systemctl start {HOST_AGENT_UNIT}`.",
            reading.unit_state
        )];
    }
    let Some(status) = &reading.status else {
        return vec![format!(
            "{HOST_AGENT_UNIT} has not written a status yet; check `journalctl -u {HOST_AGENT_UNIT}`."
        )];
    };
    let mut warnings = Vec::new();
    let oldest = reading.host_time.saturating_sub(STATUS_MAX_AGE_SECS);
    if status.updated_at < oldest {
        let age = reading.host_time.saturating_sub(status.updated_at);
        warnings.push(format!(
            "{HOST_AGENT_UNIT} has not finished a recent pass (last update {age}s ago); check \
             `journalctl -u {HOST_AGENT_UNIT}`."
        ));
    }
    if let Some(error) = &status.proxy_error {
        warnings.push(format!("host agent proxy error: {error}"));
    }
    if !status.projects.iter().any(|project| project.slug == slug) {
        warnings.push(format!(
            "host agent has not found this project ({slug}) yet"
        ));
    }
    for project in &status.projects {
        if let Some(error) = &project.error {
            warnings.push(format!("host agent error for {}: {error}", project.slug));
        }
    }
    warnings
}

/// `None` when the host has no host agent.
async fn read(session: &SshSession) -> anyhow::Result<Option<Reading>> {
    let result = session
        .execute(&format!(
            "if [ -f {HOST_AGENT_UNIT_PATH} ]; then \
             state=$(systemctl is-active {HOST_AGENT_UNIT} 2>/dev/null || true); \
             printf '%s %s\\n' \"$(date +%s)\" \"${{state:-unknown}}\"; \
             cat {HOST_AGENT_DIR}/status.json 2>/dev/null || true; fi"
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
    let (header, status) = output.split_once('\n')?;
    let mut parts = header.split_whitespace();
    let host_time = parts.next()?.parse().ok()?;
    let unit_state = parts.next().unwrap_or("active").to_string();
    Some(Reading {
        host_time,
        unit_state,
        status: serde_json::from_str(status.trim()).ok(),
    })
}

/// Why this project cannot use the proxy yet. `after` requires a pass that began later than that.
fn problem(reading: &Reading, slug: &str, after: Option<u64>) -> Option<String> {
    if !reading.is_active() {
        return Some(format!(
            "{HOST_AGENT_UNIT} is not running ({})",
            reading.unit_state
        ));
    }
    let Some(status) = &reading.status else {
        return Some("the host agent has not written a status yet".to_string());
    };
    if let Some(after) = after {
        if status.pass_started_at() <= after {
            return Some(
                "the host agent has not finished a pass after the restart yet".to_string(),
            );
        }
    }
    let oldest = reading.host_time.saturating_sub(STATUS_MAX_AGE_SECS);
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
        if !reading.is_active() {
            anyhow::bail!(
                "{HOST_AGENT_UNIT} is not running ({}) on {}; leaving jiji-proxy running so \
                 traffic is not interrupted. Start it with `systemctl start {HOST_AGENT_UNIT}` \
                 or check `journalctl -u {HOST_AGENT_UNIT}`, then retry.",
                reading.unit_state,
                session.host()
            );
        }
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

    fn reading(
        started_at: u64,
        updated_at: u64,
        proxy_error: Option<&str>,
        project_error: Option<&str>,
    ) -> Reading {
        Reading {
            host_time: 1000,
            unit_state: "active".into(),
            status: Some(HostStatus {
                version: "0.8.0".into(),
                proxy_version: "0.7.0".into(),
                started_at,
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
        let parsed = parse("1000 active\n").unwrap();
        assert!(parsed.is_active());
        assert!(parsed.status.is_none());
        let stopped = parse("1000 inactive\n").unwrap();
        assert!(!stopped.is_active());
    }

    #[test]
    fn ready_needs_a_recent_pass_without_errors_for_this_project() {
        assert_eq!(
            problem(&reading(990, 995, None, None), "shop-1", None),
            None
        );
        assert!(problem(&reading(890, 900, None, None), "shop-1", None).is_some());
        assert!(problem(&reading(990, 995, None, None), "blog-2", None).is_some());
        assert_eq!(
            problem(
                &reading(990, 995, Some("pull failed"), None),
                "shop-1",
                None
            )
            .as_deref(),
            Some("pull failed")
        );
        assert_eq!(
            problem(&reading(990, 995, None, Some("no bridge")), "shop-1", None).as_deref(),
            Some("no bridge")
        );
    }

    #[test]
    fn a_slow_pass_that_just_finished_is_not_treated_as_stale() {
        // Started 45s ago (e.g., pulling jiji-proxy), finished 2s ago.
        assert_eq!(
            problem(&reading(955, 998, None, None), "shop-1", None),
            None
        );
    }

    #[test]
    fn after_a_restart_a_pass_that_started_before_the_restart_does_not_count() {
        assert!(problem(&reading(995, 999, None, None), "shop-1", Some(995)).is_some());
        assert_eq!(
            problem(&reading(996, 999, None, None), "shop-1", Some(995)),
            None
        );
    }

    #[test]
    fn diagnose_reports_inactive_unit_proxy_errors_and_project_errors() {
        let mut inactive = reading(990, 995, None, None);
        inactive.unit_state = "failed".into();
        let warnings = diagnose_reading(&inactive, "shop-1");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("not running (failed)"));

        let broken = reading(990, 995, Some("conflict"), Some("no bridge"));
        let warnings = diagnose_reading(&broken, "blog-2");
        assert!(warnings.iter().any(|w| w.contains("conflict")));
        assert!(warnings.iter().any(|w| w.contains("blog-2")));
        assert!(warnings.iter().any(|w| w.contains("no bridge")));

        let healthy = reading(990, 995, None, None);
        assert!(diagnose_reading(&healthy, "shop-1").is_empty());
    }
}
