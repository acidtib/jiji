//! Native reconciliation of the shared, host-global jiji-proxy container and its Docker-only
//! nftables ingress DNAT rule (Phase 9, replacing `jiji-proxy-ingress-restore.service` and the
//! per-tick dependency on a CLI-driven `ensure_proxy`/`ensure_ingress_rule` SSH call). Creating or
//! recreating the container is the one operation genuinely exclusive across co-resident projects'
//! agents -- concurrent `rm -f` + `run` from two agents could otherwise race into a flapping
//! restart, or a "name already in use" failure -- so it is gated by `host_lease::try_acquire`.
//! Attaching this project's own bridge and applying the ingress DNAT rule are safe unconditionally
//! from any agent, on every tick, without the lease: they only ever add this project's own
//! attachment/target, never touch another project's, and the DNAT rule only ever needs *a*
//! currently-attached address (jiji-proxy listens on every attached interface as one process, so
//! any attached address reaches it) -- never a merged view of every project's routes.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::process::Command;

use jiji_network::{
    classify_proxy, image, BridgeEngineKind, ProxyRunNetwork, ProxyState, CONTAINER_NAME,
    INGRESS_RULES_DIR, INGRESS_TABLE,
};

use crate::engine::Engine;
use crate::host_lease;
use crate::runtime::MeshConfig;

fn engine_kind(engine: Engine) -> BridgeEngineKind {
    match engine {
        Engine::Docker => BridgeEngineKind::Docker,
        Engine::Podman => BridgeEngineKind::Podman,
    }
}

const RECREATION_WINDOW: Duration = Duration::from_secs(600);
const RECREATION_LIMIT: usize = 3;

/// This agent's own recent replacements of a running shared proxy. Hitting `RECREATION_LIMIT` within
/// `RECREATION_WINDOW` means another project's agent keeps putting a different image back, so a
/// running proxy is left alone until this agent restarts.
static RECREATIONS: Mutex<RecreationGuard> = Mutex::new(RecreationGuard::new());

#[derive(Debug)]
struct RecreationGuard {
    recent: VecDeque<Instant>,
    tripped: bool,
}

impl RecreationGuard {
    const fn new() -> Self {
        Self {
            recent: VecDeque::new(),
            tripped: false,
        }
    }

    fn record(&mut self, now: Instant) {
        self.recent.push_back(now);
        while self
            .recent
            .front()
            .is_some_and(|at| now.duration_since(*at) > RECREATION_WINDOW)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= RECREATION_LIMIT {
            self.tripped = true;
        }
    }

    /// A stopped or missing proxy is always recreated: leaving it down serves nothing.
    fn allows_replacing(&self, running: bool) -> bool {
        !(self.tripped && running)
    }
}

fn recreation_conflict(running_image: &str) -> String {
    format!(
        "jiji-proxy was replaced {RECREATION_LIMIT} times within {} minutes and now runs \
         {running_image}, not {}: another project's jiji-agent on this host keeps reconciling it \
         to a different version. This agent stopped replacing it so routes stay up. Run `jiji \
         server upgrade` for every project on this host; that also restarts this agent.",
        RECREATION_WINDOW.as_secs() / 60,
        image()
    )
}

/// What `ensure_container` left behind.
#[derive(Debug, PartialEq, Eq)]
pub enum ProxyContainer {
    Ready,
    /// Another process holds the host lease and is replacing the container.
    Busy,
    /// Running, but another agent keeps putting a different version back.
    Conflict(String),
}

/// The newest image seen on this host that this build does not pair with. Rebuilding a newer proxy
/// removes it first, so a rebuild that fails must not fall back to this build's older image.
static NEWER_IMAGE: Mutex<Option<String>> = Mutex::new(None);

fn newer_image() -> Result<std::sync::MutexGuard<'static, Option<String>>, String> {
    NEWER_IMAGE
        .lock()
        .map_err(|_| "newer proxy image lock poisoned".to_string())
}

/// Starts, creates or replaces the shared container when needed. A new container starts on the
/// first of `projects` whose bridge accepts it, so one broken bridge cannot keep the proxy down.
pub async fn ensure_container(
    engine: Engine,
    projects: &[&MeshConfig],
) -> Result<ProxyContainer, String> {
    let fingerprint = jiji_network::config_fingerprint(engine_kind(engine));
    let state = proxy_state(engine, &fingerprint).await?.state;
    // Attempt the lease even when the proxy is current. This lets an upgraded agent recover an
    // old lock inode retained by a Podman helper after a CLI-driven restart. A healthy proxy would
    // otherwise never enter the replacement branch, so the stale lease would remain indefinitely.
    let lease = host_lease::try_acquire(Path::new(host_lease::DEFAULT_PATH))
        .map_err(|error| format!("could not acquire the host proxy lease: {error}"))?;
    if state == ProxyState::Current {
        upload_daemon_config()?;
        return Ok(ProxyContainer::Ready);
    }
    if state == ProxyState::Newer {
        return Ok(ProxyContainer::Ready);
    }
    let Some(_guard) = lease.as_ref() else {
        return Ok(ProxyContainer::Busy);
    };
    // Re-check now that the lease is held: another process may have already created or recreated
    // it between the check above and acquiring the lease.
    let inspected = proxy_state(engine, &fingerprint).await?;
    match inspected.state {
        ProxyState::Current | ProxyState::Newer => {}
        ProxyState::NewerStopped => {
            if let Err(error) = run(engine.as_str(), &["start", CONTAINER_NAME]).await {
                tracing::warn!(%error, image = %inspected.image, "stopped jiji-proxy could not be started, recreating it at the same version");
                recreate(engine, &fingerprint, &inspected.image, projects).await?;
            } else {
                wait_until_running(engine).await?;
            }
        }
        ProxyState::Replace => {
            let kept = newer_image()?.clone().filter(|_| !inspected.exists);
            let allowed = RECREATIONS
                .lock()
                .map_err(|_| "proxy recreation guard lock poisoned".to_string())?
                .allows_replacing(inspected.running);
            if !allowed {
                return Ok(ProxyContainer::Conflict(recreation_conflict(
                    &inspected.image,
                )));
            }
            if let Some(image) = kept {
                recreate(engine, &fingerprint, &image, projects).await?;
            } else {
                // Must be in place before `recreate` mounts CONFIG_DIR read-only.
                upload_daemon_config()?;
                let image = image();
                run(engine.as_str(), &["pull", &image]).await?;
                recreate(engine, &fingerprint, &image, projects).await?;
            }
            if inspected.running {
                RECREATIONS
                    .lock()
                    .map_err(|_| "proxy recreation guard lock poisoned".to_string())?
                    .record(Instant::now());
            }
        }
    }
    Ok(ProxyContainer::Ready)
}

/// Attaches the proxy to one project's bridge and applies that project's ingress rules. Never
/// touches another project's attachment or rules.
pub async fn connect_project(
    engine: Engine,
    config: &MeshConfig,
    tcp_routes: &[crate::runtime::TcpRouteSpec],
) -> Result<(), String> {
    ensure_attached(engine, config).await?;
    let pid = container_pid(engine).await?;
    let address = default_route_address(pid).await?;
    // The desired listen_port set, not a live query against jiji-proxy's own route table:
    // `local_reconcile::reconcile_tcp_routes` (run every tick, same as this function) keeps
    // jiji-proxy's actual TCP routes converged to this exact same config-derived list, so it's
    // already the correct source of truth for which public ports need a DNAT rule.
    let tcp_ports: Vec<u16> = tcp_routes.iter().map(|route| route.listen_port).collect();
    // The HTTP 80/443 DNAT lines are Docker-only (Podman's own bridges already publish those
    // natively -- see `render_nftables`'s doc comment), but a TCP route's public port has no such
    // native alternative on either engine: `--publish` can only ever publish a fixed port set
    // declared at container-creation time, incompatible with adding a route without ever
    // restarting jiji-proxy. So this whole step now runs on Podman too whenever there's at least
    // one TCP route to expose, not only on Docker -- confirmed live: without this, a Podman host's
    // TCP routes were pushed into jiji-proxy's own route table successfully but were never actually
    // reachable from outside the host at all, since nothing ever published or forwarded the public
    // port to jiji-proxy's internal TCP relay listener.
    // HTTP lines go in the host-global table; TCP ports go in this project's own table so other
    // projects' agents never overwrite them.
    let tcp_table = jiji_network::tcp_ingress_table_name(&config.project_id);
    if tcp_ports.is_empty() {
        // Best effort: absent when this project never had TCP routes.
        let _ = run("nft", &["delete", "table", "ip", &tcp_table]).await;
    } else {
        apply_ingress_table(
            &tcp_table,
            &jiji_network::render_nftables(
                &tcp_table,
                address,
                &[public_host(config)?],
                false,
                &tcp_ports,
            ),
        )
        .await?;
    }

    // Unconditional on every engine, unlike the DNAT table above: jiji-proxy always listens on its
    // two internal HTTP ports regardless of route configuration, and this hook drops genuinely
    // external traffic to them regardless of which mechanism -- our own DNAT workaround, or an
    // engine's native `--publish` -- delivered the packet here (confirmed live: Podman's own
    // *native* HTTP publish path was silently dropped the exact same way a TCP route's DNAT was,
    // not just traffic through our own added ingress table; see `render_forward_accept_script`'s
    // own doc comment).
    let forward_script = jiji_network::render_forward_accept_script(address, &tcp_ports);
    crate::bridge_bringup::run_script(&forward_script).await?;

    // The host-side ingress rule above only rewrites the destination *address*, preserving a TCP
    // route's own port (see `jiji_network::render_nftables`'s doc comment): the remap to
    // jiji-proxy's fixed internal relay port must happen a second time, inside jiji-proxy's own
    // container network namespace, or `SO_ORIGINAL_DST` inside jiji-proxy has nothing to recover
    // (confirmed live -- a rewrite applied in the host's namespace comes back `ENOENT` when queried
    // from the container's separate one). Always re-applied here (even with an empty `tcp_ports`,
    // which just clears the table) so a route removed since the last tick doesn't leave a stale
    // in-netns rewrite behind.
    let relay_table = jiji_network::tcp_relay_table_name(&config.project_id);
    apply_relay_netns_nat(pid, &relay_table, &tcp_ports).await
}

fn public_host(config: &MeshConfig) -> Result<Ipv4Addr, String> {
    config
        .local_runtime
        .public_host
        .parse()
        .map_err(|error| format!("public_host is not a valid IPv4 address: {error}"))
}

/// The host-global table for ports 80 and 443, covering the address each project knows the host
/// by. Docker only; Podman publishes these ports itself.
pub async fn apply_http_ingress(engine: Engine, projects: &[&MeshConfig]) -> Result<(), String> {
    if engine != Engine::Docker {
        // Older agents left TCP ports in it.
        let _ = run("nft", &["delete", "table", "ip", INGRESS_TABLE]).await;
        return Ok(());
    }
    let address = default_route_address(container_pid(engine).await?).await?;
    let public_hosts: BTreeSet<Ipv4Addr> = projects
        .iter()
        .filter_map(|config| public_host(config).ok())
        .collect();
    let public_hosts: Vec<Ipv4Addr> = public_hosts.into_iter().collect();
    apply_ingress_table(
        INGRESS_TABLE,
        &jiji_network::render_nftables(INGRESS_TABLE, address, &public_hosts, true, &[]),
    )
    .await
}

/// The proxy's own address on the interface it answers clients through.
async fn default_route_address(pid: u32) -> Result<Ipv4Addr, String> {
    let net = format!("--net=/proc/{pid}/ns/net");
    let routes = output_of(
        "nsenter",
        &[&net, "--", "ip", "-4", "route", "show", "default"],
    )
    .await?;
    let interface = word_after(&routes, "dev")
        .ok_or_else(|| "jiji-proxy has no default route yet".to_string())?;
    let addresses = output_of(
        "nsenter",
        &[
            &net, "--", "ip", "-4", "-o", "addr", "show", "dev", interface,
        ],
    )
    .await?;
    word_after(&addresses, "inet")
        .and_then(|address| address.split('/').next()?.parse().ok())
        .ok_or_else(|| format!("jiji-proxy has no IPv4 address on {interface}"))
}

fn word_after<'a>(output: &'a str, key: &str) -> Option<&'a str> {
    output
        .split_whitespace()
        .skip_while(|word| *word != key)
        .nth(1)
}

pub async fn network_exists(engine: Engine, network: &str) -> Result<bool, String> {
    let output = Command::new(engine.as_str())
        .args(["network", "ls", "--format", "{{.Name}}"])
        .output()
        .await
        .map_err(|error| format!("could not run {engine}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "could not list {engine} networks: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|name| name.trim() == network))
}

/// jiji-proxy's own container PID as seen from the host -- the PID `nsenter --net=/proc/{pid}/ns/net`
/// needs to join its network namespace. Only ever called once `reconcile` has already confirmed the
/// container is running (via `proxy_state`/`wait_until_running` above).
async fn container_pid(engine: Engine) -> Result<u32, String> {
    let output = Command::new(engine.as_str())
        .args(["inspect", CONTAINER_NAME, "--format", "{{.State.Pid}}"])
        .output()
        .await
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "could not read jiji-proxy's PID: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u32>()
        .map_err(|error| format!("jiji-proxy reported a non-numeric PID: {error}"))
}

async fn apply_relay_netns_nat(pid: u32, table: &str, tcp_ports: &[u16]) -> Result<(), String> {
    let script = jiji_network::render_relay_netns_apply_script(pid, table, tcp_ports);
    crate::bridge_bringup::run_script(&script).await
}

fn upload_daemon_config() -> Result<(), String> {
    std::fs::create_dir_all(jiji_network::CONFIG_DIR).map_err(|error| error.to_string())?;
    let path = format!("{}/config.yml", jiji_network::CONFIG_DIR);
    std::fs::write(&path, jiji_network::render_daemon_config()).map_err(|error| error.to_string())
}

struct InspectedProxy {
    state: ProxyState,
    exists: bool,
    running: bool,
    image: String,
}

async fn proxy_state(engine: Engine, fingerprint: &str) -> Result<InspectedProxy, String> {
    let output = Command::new(engine.as_str())
        .args([
            "inspect",
            CONTAINER_NAME,
            "--format",
            "{{.State.Status}} {{index .Config.Labels \"jiji.proxy-config\"}} {{.Config.Image}}",
        ])
        .output()
        .await
        .map_err(|error| error.to_string())?;
    let inspect = String::from_utf8_lossy(&output.stdout);
    let inspect = output.status.success().then_some(inspect.trim());
    let mut fields = inspect.unwrap_or_default().split_whitespace();
    let inspected = InspectedProxy {
        state: classify_proxy(inspect, fingerprint),
        exists: inspect.is_some(),
        running: fields.next() == Some("running"),
        image: fields.nth(1).unwrap_or("an unknown image").to_string(),
    };
    match inspected.state {
        ProxyState::Newer | ProxyState::NewerStopped => {
            *newer_image()? = Some(inspected.image.clone());
        }
        ProxyState::Current => *newer_image()? = None,
        ProxyState::Replace => {}
    }
    Ok(inspected)
}

async fn recreate(
    engine: Engine,
    fingerprint: &str,
    image: &str,
    projects: &[&MeshConfig],
) -> Result<(), String> {
    std::fs::create_dir_all(jiji_network::CERTS_DIR).map_err(|error| error.to_string())?;
    let networks: Vec<ProxyRunNetwork> = projects
        .iter()
        .map(|config| ProxyRunNetwork {
            bridge_name: &config.local_runtime.bridge_network,
            proxy_address: config.local_runtime.proxy_address,
        })
        .collect();
    on_first_usable_network(&networks, |network| {
        let command = jiji_network::render_run_command(
            engine_kind(engine),
            Some(network),
            fingerprint,
            image,
        );
        async move {
            // Also clears what a failed attempt on the previous network left behind.
            remove_container(engine).await?;
            run_shell(&command).await
        }
    })
    .await?;
    wait_until_running(engine).await
}

/// Runs `create` for each network until one succeeds. The engine's errors do not reliably say
/// whether the network was at fault, so every network is tried.
async fn on_first_usable_network<'a, F, Fut>(
    networks: &'a [ProxyRunNetwork<'a>],
    create: F,
) -> Result<(), String>
where
    F: Fn(&'a ProxyRunNetwork<'a>) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let mut errors = Vec::new();
    for network in networks {
        match create(network).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                tracing::warn!(network = %network.bridge_name, %error, "jiji-proxy could not start on this network");
                errors.push(format!("on {}: {error}", network.bridge_name));
            }
        }
    }
    Err(format!(
        "could not start jiji-proxy on any project network ({})",
        errors.join("; ")
    ))
}

async fn remove_container(engine: Engine) -> Result<(), String> {
    match run_shell(&jiji_network::render_remove_command(engine_kind(engine))).await {
        Err(error) if !jiji_network::is_missing_container_error(&error) => {
            Err(format!("could not replace jiji-proxy: {error}"))
        }
        _ => Ok(()),
    }
}

async fn wait_until_running(engine: Engine) -> Result<(), String> {
    for _ in 0..30 {
        let output = Command::new(engine.as_str())
            .args(["inspect", CONTAINER_NAME, "--format", "{{.State.Status}}"])
            .output()
            .await
            .map_err(|error| error.to_string())?;
        if output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "running" {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Err("jiji-proxy did not become ready within 30 seconds".to_string())
}

/// Idempotently attaches jiji-proxy to this project's bridge at its pinned `proxy_address`,
/// additive only -- never touches any other network jiji-proxy might already be attached to for
/// other projects.
async fn ensure_attached(engine: Engine, config: &MeshConfig) -> Result<(), String> {
    let output = Command::new(engine.as_str())
        .args([
            "inspect",
            CONTAINER_NAME,
            "--format",
            "{{json .NetworkSettings.Networks}}",
        ])
        .output()
        .await
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "jiji-proxy is unavailable: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let networks = String::from_utf8_lossy(&output.stdout);
    if let Some(existing) =
        jiji_network::attached_address(&networks, &config.local_runtime.bridge_network)
    {
        if existing == config.local_runtime.proxy_address {
            return repair_stale_attachment(engine, config).await;
        }
        return Err(format!(
            "jiji-proxy is already attached to '{}' with address {existing}, expected {}",
            config.local_runtime.bridge_network, config.local_runtime.proxy_address
        ));
    }
    connect(engine, config).await
}

async fn connect(engine: Engine, config: &MeshConfig) -> Result<(), String> {
    run(
        engine.as_str(),
        &[
            "network",
            "connect",
            "--ip",
            &config.local_runtime.proxy_address.to_string(),
            &config.local_runtime.bridge_network,
            CONTAINER_NAME,
        ],
    )
    .await
}

/// Minimum time between two repairs of one network's attachment, since each briefly disconnects it.
const REATTACH_INTERVAL: Duration = Duration::from_secs(60);
static REATTACHED: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());

/// Rebuilding a deleted bridge leaves the engine reporting an attachment whose interface is no
/// longer a port of that bridge. Reconnecting makes the engine create a new one.
async fn repair_stale_attachment(engine: Engine, config: &MeshConfig) -> Result<(), String> {
    if attached_to_live_bridge(engine, config).await? {
        return Ok(());
    }
    let network = &config.local_runtime.bridge_network;
    {
        let mut reattached = REATTACHED
            .lock()
            .map_err(|_| "proxy reattachment lock poisoned".to_string())?;
        if reattached
            .get(network)
            .is_some_and(|at| at.elapsed() < REATTACH_INTERVAL)
        {
            return Err(format!(
                "jiji-proxy is still not connected to bridge {} after reattaching it; retrying within {} seconds",
                config.local_runtime.bridge_interface,
                REATTACH_INTERVAL.as_secs()
            ));
        }
        reattached.insert(network.clone(), Instant::now());
    }
    tracing::warn!(%network, "jiji-proxy lost its bridge port, reattaching it");
    run(
        engine.as_str(),
        &["network", "disconnect", "--force", network, CONTAINER_NAME],
    )
    .await?;
    connect(engine, config).await
}

async fn attached_to_live_bridge(engine: Engine, config: &MeshConfig) -> Result<bool, String> {
    let bridge = &config.local_runtime.bridge_interface;
    let ports = output_of("ip", &["-o", "link", "show", "master", bridge])
        .await
        .map_err(|error| {
            format!("bridge {bridge} is not up; this project's jiji-agent creates it: {error}")
        })?;
    let namespace = format!("--net=/proc/{}/ns/net", container_pid(engine).await?);
    let address = format!("{}/32", config.local_runtime.proxy_address);
    let addresses = output_of(
        "nsenter",
        &[
            &namespace, "ip", "-o", "-4", "address", "show", "to", &address,
        ],
    )
    .await?;
    let Some(interface) = addresses.split_whitespace().nth(1) else {
        return Ok(false);
    };
    let link = output_of(
        "nsenter",
        &[&namespace, "ip", "-o", "link", "show", "dev", interface],
    )
    .await?;
    Ok(peer_index(&link).is_some_and(|peer| link_indices(&ports).any(|index| index == peer)))
}

/// Interface indices from `ip -o link show` lines such as `57: veth1a2b@if2: <BROADCAST,...`.
fn link_indices(output: &str) -> impl Iterator<Item = u32> + '_ {
    output
        .lines()
        .filter_map(|line| line.split(':').next()?.trim().parse().ok())
}

/// The other end of a veth pair: 57 for `2: eth0@if57: <BROADCAST,...`.
fn peer_index(link: &str) -> Option<u32> {
    let name = link.split_whitespace().nth(1)?;
    name.trim_end_matches(':').split_once("@if")?.1.parse().ok()
}

async fn apply_ingress_table(table: &str, ruleset: &str) -> Result<(), String> {
    std::fs::create_dir_all(INGRESS_RULES_DIR).map_err(|error| error.to_string())?;
    let rules_path = format!("{INGRESS_RULES_DIR}/{table}.nft");
    std::fs::write(&rules_path, ruleset).map_err(|error| error.to_string())?;
    // Pre-creating the table tolerates a cold boot, when it doesn't exist yet and the ruleset's own
    // leading `delete table` line would otherwise fail -- always ignored, matching the CLI's own
    // `2>/dev/null || true` for the identical case.
    let _ = run("nft", &["add", "table", "ip", table]).await;
    run("nft", &["--file", &rules_path]).await?;
    Ok(())
}

async fn run(binary: &str, args: &[&str]) -> Result<(), String> {
    output_of(binary, args).await.map(|_| ())
}

async fn output_of(binary: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(binary)
        .args(args)
        .output()
        .await
        .map_err(|error| format!("could not run {binary}: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

async fn run_shell(command: &str) -> Result<(), String> {
    let output = Command::new("sh")
        .arg("-c")
        .arg(command)
        .output()
        .await
        .map_err(|error| format!("could not run shell command: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_default_route_and_its_address_are_read() {
        let routes = "default via 100.112.0.1 dev eth0 \ndefault via 100.100.0.1 dev eth1 \n";
        assert_eq!(word_after(routes, "dev"), Some("eth0"));
        let addresses = "2: eth0    inet 100.112.0.3/21 brd 100.112.7.255 scope global eth0";
        assert_eq!(word_after(addresses, "inet"), Some("100.112.0.3/21"));
        assert_eq!(word_after("", "dev"), None);
    }

    #[test]
    fn a_few_recreations_do_not_trip_the_guard() {
        let mut guard = RecreationGuard::new();
        let start = Instant::now();
        guard.record(start);
        guard.record(start + Duration::from_secs(15));
        assert!(guard.allows_replacing(true));
    }

    #[test]
    fn repeated_recreations_stop_replacing_a_running_proxy() {
        let mut guard = RecreationGuard::new();
        let start = Instant::now();
        for seconds in [0, 15, 30] {
            guard.record(start + Duration::from_secs(seconds));
        }
        assert!(!guard.allows_replacing(true));
        assert!(
            guard.allows_replacing(false),
            "a stopped proxy is still recreated"
        );
    }

    #[test]
    fn recreations_outside_the_window_do_not_count() {
        let mut guard = RecreationGuard::new();
        let start = Instant::now();
        guard.record(start);
        guard.record(start + Duration::from_secs(400));
        guard.record(start + Duration::from_secs(800));
        assert!(guard.allows_replacing(true));
    }

    #[test]
    fn the_conflict_message_names_the_running_image_and_the_fix() {
        let message = recreation_conflict("ghcr.io/acidtib/jiji-proxy:v0.6.1");
        assert!(message.contains("v0.6.1"));
        assert!(message.contains("jiji server upgrade"));
    }

    fn network(name: &str) -> ProxyRunNetwork<'_> {
        ProxyRunNetwork {
            bridge_name: name,
            proxy_address: Ipv4Addr::new(10, 0, 0, 2),
        }
    }

    #[tokio::test]
    async fn a_broken_first_network_does_not_stop_the_proxy_starting_on_the_second() {
        let networks = [network("broken"), network("healthy"), network("unused")];
        let attempts = Mutex::new(Vec::new());
        let result = on_first_usable_network(&networks, |network| {
            attempts.lock().unwrap().push(network.bridge_name);
            async move {
                if network.bridge_name == "broken" {
                    Err("address already in use".to_string())
                } else {
                    Ok(())
                }
            }
        })
        .await;
        assert_eq!(result, Ok(()));
        assert_eq!(*attempts.lock().unwrap(), ["broken", "healthy"]);
    }

    #[tokio::test]
    async fn every_networks_error_is_reported_when_none_works() {
        let networks = [network("one"), network("two")];
        let error = on_first_usable_network(&networks, |network| async move {
            Err(format!("{} failed", network.bridge_name))
        })
        .await
        .unwrap_err();
        assert!(error.contains("on one: one failed"), "{error}");
        assert!(error.contains("on two: two failed"), "{error}");
    }

    #[test]
    fn a_veth_is_matched_to_its_bridge_port_by_index() {
        let ports = "57: veth1a2b@if2: <BROADCAST,MULTICAST,UP> mtu 1420 master jiji0\n\
                     61: veth3c4d@if3: <BROADCAST,MULTICAST,UP> mtu 1420 master jiji0\n";
        assert_eq!(link_indices(ports).collect::<Vec<_>>(), [57, 61]);
        assert_eq!(
            peer_index("3: eth1@if61: <BROADCAST,UP> mtu 1420"),
            Some(61)
        );
        assert_eq!(peer_index("1: lo: <LOOPBACK,UP> mtu 65536"), None);
        assert_eq!(link_indices("").count(), 0);
    }

    #[test]
    fn engine_kind_maps_agent_engine_to_bridge_engine_kind() {
        assert_eq!(engine_kind(Engine::Docker), BridgeEngineKind::Docker);
        assert_eq!(engine_kind(Engine::Podman), BridgeEngineKind::Podman);
    }
}
