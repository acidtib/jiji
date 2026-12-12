//! Docker-in-Docker integration suite, host agent: two projects on vm1, then the host agent
//! installed beside their agents. Proves the project agents leave the shared proxy alone from
//! then on, and that the host agent alone rebuilds it for both projects, including after a bridge
//! is lost, when one project's bridge cannot take the proxy, and when the proxy is a newer version.
//!
//! Requires `JIJI_DOCKER_TESTS=1` and the compose stack already up (`mise test-docker` runs
//! both); otherwise this test skips itself (`docker_support::skip_unless_enabled`).

mod docker_support;

use std::path::Path;
use std::time::{Duration, Instant};

const WEB_PROJECT: &str = "jijidockerhosta";
const OTHER_PROJECT: &str = "jijidockerhostb";
const HOST_BINARY: &str = "/etc/jiji/host/bin/jiji-agent";

fn run(config: &Path, args: &[&str]) {
    let output = docker_support::run_jiji(config, args);
    assert!(
        output.status.success(),
        "jiji {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn vm1(command: &str) {
    let output = docker_support::exec_vm1(&["sh", "-c", command]);
    assert!(
        output.status.success(),
        "`{command}` failed on vm1: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn proxy_networks() -> String {
    docker_support::exec_vm1_stdout(&[
        "podman",
        "inspect",
        "jiji-proxy",
        "--format",
        "{{json .NetworkSettings.Networks}}",
    ])
}

fn wait_for(what: &str, timeout: Duration, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + timeout;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}; host agent log:\n{}",
            docker_support::exec_vm1_stdout(&[
                "journalctl",
                "-u",
                jiji_agent::host_agent::HOST_AGENT_UNIT,
                "--no-pager",
                "-n",
                "40",
            ])
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn host_status() -> Option<jiji_agent::host_agent::HostStatus> {
    serde_json::from_str(&docker_support::exec_vm1_stdout(&[
        HOST_BINARY,
        "host-status",
    ]))
    .ok()
}

fn wait_for_clean_status() {
    wait_for("a clean status", Duration::from_secs(60), || {
        host_status().is_some_and(|status| {
            status.proxy_error.is_none()
                && status.projects.len() == 2
                && status
                    .projects
                    .iter()
                    .all(|project| project.error.is_none())
        })
    });
}

fn wait_for_web() {
    docker_support::wait_for_http_ok(
        docker_support::PROXY_TEST_HOST,
        "/",
        Duration::from_secs(60),
    );
}

fn proxy_is(expected: &str) -> bool {
    docker_support::exec_vm1_stdout(&[
        "podman",
        "inspect",
        "jiji-proxy",
        "--format",
        "{{.State.Status}} {{.Config.Image}}",
    ])
    .trim()
        == expected
}

fn web_proxy_address() -> String {
    jiji_network::attached_address(
        &proxy_networks(),
        &jiji_network::bridge_network_name(WEB_PROJECT),
    )
    .expect("the proxy is attached to the web project")
    .to_string()
}

fn delete_web_bridge_and_wait_for_repair() {
    let address = web_proxy_address();
    let link_up = || docker_support::exec_vm1_ok(&["ping", "-c", "1", "-W", "1", &address]);
    let proxy_id = || {
        docker_support::exec_vm1_stdout(&["podman", "inspect", "jiji-proxy", "--format", "{{.Id}}"])
    };
    assert!(link_up());
    let id_before = proxy_id();
    vm1(&format!(
        "ip link delete {}",
        jiji_network::bridge_interface_name(WEB_PROJECT)
    ));
    assert!(!link_up());
    wait_for("the proxy reconnected", Duration::from_secs(90), link_up);
    assert_eq!(id_before, proxy_id(), "reconnecting must not recreate it");
    wait_for_web();
}

#[test]
fn the_host_agent_alone_rebuilds_the_shared_proxy_for_every_project() {
    if docker_support::skip_unless_enabled() {
        return;
    }

    docker_support::wait_for_vm1_ready(Duration::from_secs(60));

    let web_dir = tempfile::tempdir().expect("create tempdir");
    let other_dir = tempfile::tempdir().expect("create tempdir");
    let web = docker_support::write_config_with_proxied_web_service(web_dir.path(), WEB_PROJECT);
    let other = docker_support::write_config(other_dir.path(), OTHER_PROJECT);
    run(&web, &["server", "setup", "-y"]);
    run(&web, &["deploy", "-y"]);
    run(&other, &["server", "setup", "-y"]);

    // Without a host agent, the project's own agent repairs both.
    delete_web_bridge_and_wait_for_repair();

    let unit =
        jiji_agent::systemd::render_host_unit(Path::new(HOST_BINARY), jiji_agent::Engine::Podman);
    let installed = docker_support::exec_service_with_stdin(
        "vm1",
        &[
            "sh",
            "-c",
            &format!(
                "install -D -m 0644 /dev/stdin /etc/systemd/system/{unit_name} \
                 && install -D -m 0755 {project_binary} {HOST_BINARY} && systemctl daemon-reload",
                unit_name = jiji_agent::host_agent::HOST_AGENT_UNIT,
                project_binary = jiji_agent::AgentPaths::default_for_project(WEB_PROJECT)
                    .binary_path
                    .display(),
            ),
        ],
        unit.as_bytes(),
    );
    assert!(installed.status.success());

    // Let a pass that began before the unit existed finish.
    std::thread::sleep(Duration::from_secs(10));
    vm1("podman rm -f jiji-proxy");
    std::thread::sleep(Duration::from_secs(15));
    assert!(
        !docker_support::exec_vm1_ok(&["podman", "container", "exists", "jiji-proxy"]),
        "a project agent recreated the proxy while the host agent owns it"
    );

    vm1("systemctl enable --now jiji-host-agent.service");
    wait_for_web();
    let other_network = jiji_network::bridge_network_name(OTHER_PROJECT);
    wait_for("both projects attached", Duration::from_secs(30), || {
        proxy_networks().contains(&other_network)
    });
    wait_for_clean_status();

    // The project agent rebuilds a deleted bridge, the host agent reconnects the proxy.
    delete_web_bridge_and_wait_for_repair();
    wait_for_clean_status();

    // The web project sorts first, and its bridge now refuses the proxy's address. The proxy still
    // comes back for the other project, at the newer version it was already running.
    let web_network = jiji_network::bridge_network_name(WEB_PROJECT);
    let web_address = web_proxy_address();
    let newer = "ghcr.io/acidtib/jiji-proxy:v99.0.0";
    let newer_run = jiji_network::render_run_command(
        jiji_network::BridgeEngineKind::Podman,
        Some(&jiji_network::ProxyRunNetwork {
            bridge_name: &web_network,
            proxy_address: web_address.parse().expect("an address"),
        }),
        "v1-podman",
        newer,
    );
    vm1(&format!(
        "systemctl stop jiji-host-agent.service; podman rm -f jiji-proxy; \
         podman tag {} {newer} && {newer_run} && podman stop jiji-proxy \
         && systemctl start jiji-host-agent.service",
        jiji_network::image()
    ));
    wait_for("the newer proxy started", Duration::from_secs(60), || {
        proxy_is(&format!("running {newer}"))
    });
    wait_for_web();
    vm1(&format!(
        "systemctl stop jiji-host-agent.service; podman stop jiji-proxy; \
         podman run -d --name address-holder --network {web_network} --ip {web_address} \
         docker.io/library/nginx:alpine && systemctl start jiji-host-agent.service"
    ));
    wait_for(
        "the proxy on the other bridge",
        Duration::from_secs(90),
        || proxy_is(&format!("running {newer}")) && proxy_networks().contains(&other_network),
    );
    wait_for(
        "only the web project in error",
        Duration::from_secs(30),
        || {
            host_status().is_some_and(|status| {
                let failing: Vec<bool> = status
                    .projects
                    .iter()
                    .map(|project| project.error.is_some())
                    .collect();
                status.proxy_error.is_none() && failing == [true, false]
            })
        },
    );
    vm1("podman rm -f address-holder");
    wait_for_clean_status();
    wait_for_web();

    // The proxy keeps serving while its owner is down.
    vm1("systemctl stop jiji-host-agent.service");
    docker_support::wait_for_http_ok(docker_support::PROXY_TEST_HOST, "/", Duration::from_secs(5));

    vm1("systemctl disable jiji-host-agent.service; \
         rm -rf /etc/systemd/system/jiji-host-agent.service /etc/jiji/host; \
         systemctl daemon-reload");
    run(&web, &["service", "remove", "-y", "-S", "web"]);
    run(&web, &["server", "teardown", "-y"]);
    run(&other, &["server", "teardown", "-y"]);
}
