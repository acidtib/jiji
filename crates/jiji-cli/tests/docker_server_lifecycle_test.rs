//! Docker-in-Docker integration suite: `jiji server setup` -> real state
//! assertions -> `jiji server teardown`, against `vm1` (see `test/docker/compose.yml`), a
//! privileged container running its own systemd. Nothing here is mocked: Podman is really
//! installed by jiji's own static-binary install path, the `jiji-agent` systemd unit is really
//! started, and the WireGuard interface is really brought up against the host kernel's
//! `wireguard` module.
//!
//! Requires `JIJI_DOCKER_TESTS=1` and the compose stack already up (`mise test-docker` runs
//! both); otherwise this test skips itself (`docker_support::skip_unless_enabled`).

mod docker_support;

use std::time::Duration;

#[test]
fn server_setup_starts_real_agent_and_teardown_removes_it() {
    if docker_support::skip_unless_enabled() {
        return;
    }

    docker_support::wait_for_vm1_ready(Duration::from_secs(60));

    let dir = tempfile::tempdir().expect("create tempdir");
    let project = "jijidockertest";
    let config_path = docker_support::write_config(dir.path(), project);

    let setup = docker_support::run_jiji(&config_path, &["server", "setup", "-y"]);
    assert!(
        setup.status.success(),
        "jiji server setup failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&setup.stdout),
        String::from_utf8_lossy(&setup.stderr),
    );

    let unit = format!(
        "jiji-agent-{}.service",
        jiji_network::systemd_unit_slug(project)
    );
    let iface = jiji_network::wireguard_interface_name(project);

    let podman_info = docker_support::exec_vm1(&["podman", "info"]);
    assert!(
        podman_info.status.success(),
        "podman info failed on vm1 after server setup:\nstderr: {}",
        String::from_utf8_lossy(&podman_info.stderr),
    );

    let unit_status = docker_support::exec_vm1_stdout(&["systemctl", "is-active", &unit]);
    assert_eq!(
        unit_status.trim(),
        "active",
        "expected {unit} to be active on vm1 after server setup"
    );

    let wg_show = docker_support::exec_vm1(&["wg", "show", &iface]);
    assert!(
        wg_show.status.success(),
        "wg show {iface} failed on vm1 after server setup:\nstderr: {}",
        String::from_utf8_lossy(&wg_show.stderr),
    );

    let diagnostics = docker_support::run_jiji(&config_path, &["network", "diagnostics"]);
    assert!(
        diagnostics.status.success(),
        "jiji network diagnostics failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&diagnostics.stdout),
        String::from_utf8_lossy(&diagnostics.stderr),
    );

    let teardown = docker_support::run_jiji(&config_path, &["server", "teardown", "-y"]);
    assert!(
        teardown.status.success(),
        "jiji server teardown failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&teardown.stdout),
        String::from_utf8_lossy(&teardown.stderr),
    );

    assert!(
        !docker_support::exec_vm1_ok(&["systemctl", "is-active", &unit]),
        "expected {unit} to be gone from vm1 after server teardown"
    );
    assert!(
        !docker_support::exec_vm1_ok(&["ip", "link", "show", &iface]),
        "expected {iface} to be gone from vm1 after server teardown"
    );
}

/// With project B's agent down and the proxy stopped, the proxy lists no routes, but B still
/// depends on it and on the certificates it holds.
#[test]
fn teardown_keeps_the_stopped_shared_proxy_and_certs_while_another_project_remains() {
    if docker_support::skip_unless_enabled() {
        return;
    }

    docker_support::wait_for_vm1_ready(Duration::from_secs(60));

    let dir_a = tempfile::tempdir().expect("create tempdir");
    let dir_b = tempfile::tempdir().expect("create tempdir");
    let config_a = docker_support::write_config(dir_a.path(), "jijidockershareda");
    let config_b = docker_support::write_config(dir_b.path(), "jijidockersharedb");
    let run = |config: &std::path::Path, args: &[&str]| {
        let output = docker_support::run_jiji(config, args);
        assert!(
            output.status.success(),
            "jiji {args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    run(&config_a, &["server", "setup", "-y"]);
    run(&config_b, &["server", "setup", "-y"]);

    let unit_b = format!(
        "jiji-agent-{}.service",
        jiji_network::systemd_unit_slug("jijidockersharedb")
    );
    let certificate = "/etc/jiji/certs/b.jiji.test.crt";
    for command in [
        vec!["systemctl", "stop", &unit_b],
        vec!["touch", certificate],
    ] {
        assert!(docker_support::exec_vm1_ok(&command), "{command:?}");
    }
    // A's agent restarts a stopped proxy, so it goes down too.
    let unit_a = format!(
        "jiji-agent-{}.service",
        jiji_network::systemd_unit_slug("jijidockershareda")
    );
    assert!(docker_support::exec_vm1_ok(&["systemctl", "stop", &unit_a]));
    assert!(docker_support::exec_vm1_ok(&[
        "podman",
        "stop",
        "jiji-proxy"
    ]));

    let torn_down = run(&config_a, &["server", "teardown", "-y"]);
    assert!(torn_down.contains(&unit_b), "{torn_down}");
    assert!(
        docker_support::exec_vm1_ok(&["test", "-e", certificate]),
        "project A's teardown deleted project B's certificate"
    );

    // B's agent stays stopped, so nothing brings the container back before B's own teardown.
    assert!(docker_support::exec_vm1_ok(&[
        "podman",
        "rm",
        "-f",
        "jiji-proxy"
    ]));
    run(&config_b, &["server", "teardown", "-y"]);
    assert!(
        !docker_support::exec_vm1_ok(&["test", "-e", certificate]),
        "the last project's teardown should remove the certificates even without a container"
    );
}
