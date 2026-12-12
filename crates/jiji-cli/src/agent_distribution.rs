//! Spike: distributing `jiji-agent` so `jiji server setup` no longer requires an agent binary
//! sitting next to the CLI.
//!
//! Resolution order (`jiji server setup`):
//! 1. `JIJI_AGENT_BINARY` (explicit override, unchanged behavior)
//! 2. a `jiji-agent` binary next to the running `jiji` (dev builds and `mise install`,
//!    unchanged behavior)
//! 3. a download from `jiji-agent`'s own GitHub release (`jiji-agent-v{version}`, `jiji-agent`
//!    being versioned/released independently of this CLI) on each remote host being set up,
//!    verified on the host against the release's `.sha256` sidecar before install.
//!
//! Env overrides (all optional, for tests / self-hosted mirrors / unreleased builds):
//! - `JIJI_AGENT_BINARY`: local binary path, highest priority (pre-existing)
//! - `JIJI_AGENT_VERSION`: version tag to fetch (default:
//!   `version_requirements::AGENT_BUILD_VERSION`, the exact `jiji-agent`
//!   release this CLI was built alongside -- distinct from
//!   `version_requirements::MIN_AGENT_VERSION`, the lower, hand-maintained
//!   floor `agent_client::check_version` enforces against an already-running
//!   agent; see that module's docs for why a fresh install always targets
//!   the build-paired release even though the compatibility floor moves
//!   independently)
//! - `JIJI_RELEASE_BASE_URL`: release base URL (default: `https://github.com/acidtib/jiji`)

use std::path::{Path, PathBuf};

pub const DEFAULT_RELEASE_BASE_URL: &str = "https://github.com/acidtib/jiji";

pub(crate) fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

pub struct ManagedAgentDownload {
    pub version: String,
    pub base_url: String,
}

/// Reads the env-derived settings for the download fallback.
pub fn managed_download_config() -> ManagedAgentDownload {
    ManagedAgentDownload {
        version: env_nonempty("JIJI_AGENT_VERSION")
            .unwrap_or_else(|| crate::version_requirements::AGENT_BUILD_VERSION.to_string()),
        base_url: env_nonempty("JIJI_RELEASE_BASE_URL")
            .unwrap_or_else(|| DEFAULT_RELEASE_BASE_URL.to_string()),
    }
}

pub enum AgentBinarySource {
    Local(PathBuf),
    Managed(ManagedAgentDownload),
}

/// A locally discovered `jiji-agent` binary's version, relative to
/// `version_requirements::AGENT_BUILD_VERSION`. `Unknown` covers both an unparseable version
/// string and a binary old enough to predate the `version` subcommand entirely (its invocation
/// fails outright) -- neither can be proven current, so both are treated the same as `Outdated`
/// by every caller.
enum LocalAgentVersion {
    Current,
    Outdated(String),
    Unknown,
}

/// Runs `{path} version` locally (a fast, trusted, non-networked call -- no different from
/// shelling out to a local `docker`/`podman`) and compares the result against
/// `AGENT_BUILD_VERSION`. This exists because `jiji update` only ever replaces the `jiji` binary
/// on disk, never the `jiji-agent` sitting beside it (see that command's own docs); without this
/// check, a `jiji-agent` left over from before an update silently gets uploaded again as-is,
/// `ensure_agent`'s hash comparison correctly finds it unchanged, and the run reports the host as
/// "already current" even though it never reached the version this CLI actually requires
/// (confirmed live).
async fn local_agent_binary_version(path: &Path) -> LocalAgentVersion {
    let Ok(result) = crate::local_exec::run_captured(
        &path.display().to_string(),
        &["version".to_string()],
        None,
        None,
    )
    .await
    else {
        return LocalAgentVersion::Unknown;
    };
    let found = result.stdout.trim().to_string();
    if !result.success || found.is_empty() {
        return LocalAgentVersion::Unknown;
    }
    match (
        crate::engine::parse_version(&found),
        crate::engine::parse_version(crate::version_requirements::AGENT_BUILD_VERSION),
    ) {
        (Some(found_semver), Some(required_semver)) if found_semver >= required_semver => {
            LocalAgentVersion::Current
        }
        _ => LocalAgentVersion::Outdated(found),
    }
}

/// Shared by `server setup` and `server upgrade`: resolves where the jiji-agent binary to
/// install comes from (local discovery, explicit env override, or the GitHub release download).
/// `bail_context` and `download_notice` carry each command's own wording.
pub async fn resolve_agent_binary_source(
    bail_context: &str,
    download_notice: impl FnOnce(&str) -> String,
) -> anyhow::Result<AgentBinarySource> {
    Ok(match crate::agent_install::find_local_agent_binary() {
        crate::agent_install::LocalAgentBinary::Found { path, explicit } => {
            match local_agent_binary_version(&path).await {
                LocalAgentVersion::Current => AgentBinarySource::Local(path),
                LocalAgentVersion::Outdated(found) if explicit => {
                    anyhow::bail!(
                        "{bail_context}: JIJI_AGENT_BINARY={} is v{found}, but this jiji requires \
                         at least v{}. Rebuild it (`mise install`) or point JIJI_AGENT_BINARY at a \
                         matching build.",
                        path.display(),
                        crate::version_requirements::AGENT_BUILD_VERSION
                    );
                }
                LocalAgentVersion::Unknown if explicit => {
                    anyhow::bail!(
                        "{bail_context}: JIJI_AGENT_BINARY={} did not report its own version (too \
                         old, or not a jiji-agent binary at all). Rebuild it (`mise install`) or \
                         point JIJI_AGENT_BINARY at a matching build.",
                        path.display()
                    );
                }
                LocalAgentVersion::Outdated(found) => {
                    let download = managed_download_config();
                    jiji_tui::Ui::warn(&format!(
                        "Local jiji-agent binary at {} is v{found}, below the v{} this jiji \
                         requires; downloading jiji-agent v{} from the release instead. Run \
                         `mise install` to rebuild it locally and skip this download next time.",
                        path.display(),
                        crate::version_requirements::AGENT_BUILD_VERSION,
                        download.version,
                    ));
                    AgentBinarySource::Managed(download)
                }
                LocalAgentVersion::Unknown => {
                    let download = managed_download_config();
                    jiji_tui::Ui::warn(&format!(
                        "Local jiji-agent binary at {} did not report its own version (too old, \
                         or not a jiji-agent binary at all); downloading jiji-agent v{} from the \
                         release instead. Run `mise install` to rebuild it locally and skip this \
                         download next time.",
                        path.display(),
                        download.version,
                    ));
                    AgentBinarySource::Managed(download)
                }
            }
        }
        crate::agent_install::LocalAgentBinary::ExplicitOverrideInvalid(message) => {
            anyhow::bail!("{bail_context}: {message}");
        }
        crate::agent_install::LocalAgentBinary::NotConfigured => {
            let download = managed_download_config();
            jiji_tui::Ui::say(&download_notice(&download.version), 1);
            AgentBinarySource::Managed(download)
        }
    })
}

/// Renders the host-side download: picks the asset for the host's architecture, verifies it
/// against the release's `.sha256`, and leaves it at `staged` once it passes
/// `agent_install::SELF_TEST_FUNCTION`. Skips the download when `installed` is already that
/// release. The last line of its output is the binary to run, see `host_agent::install`.
pub fn remote_download_script(
    base_url: &str,
    version: &str,
    installed: &Path,
    staged: &Path,
) -> String {
    format!(
        "set -eu; \
{self_test}\
arch=$(uname -m); \
case \"$arch\" in \
x86_64|amd64) asset=jiji-agent-linux-x86_64 ;; \
aarch64|arm64) asset=jiji-agent-linux-arm64 ;; \
*) echo \"jiji-agent: unsupported architecture '$arch' (expected x86_64/amd64/aarch64/arm64)\" >&2; exit 1 ;; \
esac; \
tmp=$(mktemp -d); \
trap 'rm -rf \"$tmp\"' EXIT; \
curl -fsSL --retry 3 \"{base_url}/releases/download/jiji-agent-v{version}/$asset.sha256\" -o \"$tmp/$asset.sha256\"; \
expected=$(awk '{{print $1}}' \"$tmp/$asset.sha256\"); \
if [ -f {installed} ] && [ \"$(sha256sum {installed} | awk '{{print $1}}')\" = \"$expected\" ]; then jiji_agent_self_test {installed}; echo {installed}; exit 0; fi; \
curl -fsSL --retry 3 \"{base_url}/releases/download/jiji-agent-v{version}/$asset\" -o \"$tmp/$asset\"; \
actual=$(sha256sum \"$tmp/$asset\" | awk '{{print $1}}'); \
if [ \"$expected\" != \"$actual\" ]; then echo \"jiji-agent: sha256 mismatch for $asset (expected $expected, got $actual)\" >&2; exit 1; fi; \
install -D -m 0755 \"$tmp/$asset\" {staged}; \
if ! jiji_agent_self_test {staged}; then rm -f {staged}; exit 1; fi; \
echo {staged}",
        self_test = crate::agent_install::SELF_TEST_FUNCTION,
        installed = installed.display(),
        staged = staged.display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the whole rendered script with `curl` stubbed to serve `release` files by name, so
    /// `set -eu`, the hash-match branch, and the self-test run together.
    struct ScriptFixture {
        dir: tempfile::TempDir,
        binary: PathBuf,
    }

    impl ScriptFixture {
        fn new(release_binary: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().expect("tempdir");
            let write = |path: &Path, body: &str| {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, body).unwrap();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
            };
            let asset = match std::env::consts::ARCH {
                "aarch64" => "jiji-agent-linux-arm64",
                _ => "jiji-agent-linux-x86_64",
            };
            let release = dir.path().join("release");
            let binary_body = format!("#!/bin/sh\n{release_binary}\n");
            write(&release.join(asset), &binary_body);
            write(
                &release.join(format!("{asset}.sha256")),
                &format!(
                    "{}  {asset}\n",
                    crate::agent_install::hex_sha256(binary_body.as_bytes())
                ),
            );
            write(
                &dir.path().join("stubs/curl"),
                &format!(
                    "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in -o) out=$2; shift 2;; \
                     --retry) shift 2;; -*) shift;; *) url=$1; shift;; esac; done\n\
                     cp {}/\"$(basename \"$url\")\" \"$out\"\n",
                    release.display()
                ),
            );
            let binary = dir.path().join("agent/bin/jiji-agent");
            Self { dir, binary }
        }

        fn install(&self, body: &str) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(self.binary.parent().unwrap()).unwrap();
            std::fs::write(&self.binary, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&self.binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn run(&self) -> std::process::Output {
            let script = remote_download_script(
                "https://example.invalid",
                "0.0.0",
                &self.binary,
                &self.staged(),
            );
            let path = std::env::var("PATH").unwrap_or_default();
            std::process::Command::new("sh")
                .arg("-c")
                .arg(script)
                .env(
                    "PATH",
                    format!("{}:{path}", self.dir.path().join("stubs").display()),
                )
                .output()
                .expect("run script")
        }

        fn staged(&self) -> PathBuf {
            self.dir.path().join("staged/jiji-agent")
        }

        fn last_line(output: &std::process::Output) -> String {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .last()
                .unwrap_or_default()
                .to_string()
        }
    }

    #[test]
    fn a_new_release_is_staged_without_touching_the_installed_binary() {
        let fixture = ScriptFixture::new("echo new");
        fixture.install("echo old");

        let output = fixture.run();

        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            ScriptFixture::last_line(&output),
            fixture.staged().display().to_string()
        );
        assert!(std::fs::read_to_string(fixture.staged())
            .unwrap()
            .contains("echo new"));
        assert!(std::fs::read_to_string(&fixture.binary)
            .unwrap()
            .contains("echo old"));
    }

    #[test]
    fn a_release_that_dies_with_sigill_is_not_staged() {
        let fixture = ScriptFixture::new("kill -ILL $$");

        let output = fixture.run();

        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("needs a newer CPU"), "{stderr}");
        assert!(!fixture.staged().exists());
    }

    #[test]
    fn an_installed_release_is_used_as_it_is() {
        let fixture = ScriptFixture::new("echo current");
        fixture.install("echo current");

        let output = fixture.run();

        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            ScriptFixture::last_line(&output),
            fixture.binary.display().to_string()
        );
        assert!(!fixture.staged().exists());
    }
}
