//! Docker-in-Docker integration suite: `jiji server setup` -> `jiji deploy` of a
//! proxied service -> a real HTTP request through jiji-proxy -> `jiji service remove`, against
//! `vm1` (see `test/docker/compose.yml`). Proves the health-gated deploy transaction and
//! jiji-proxy's nftables ingress actually route real traffic, not just that the right shell
//! commands get rendered.
//!
//! Deliberately uses a stock `nginx:alpine` image rather than `build:`/a local registry, to keep
//! the deploy-transaction/proxy-routing assertions here independent of the build pipeline; see
//! `docker_build_deploy_test.rs` for that, and AGENTS.md's "Docker-in-Docker integration suite"
//! section for the full current coverage.
//!
//! Requires `JIJI_DOCKER_TESTS=1` and the compose stack already up (`mise test-docker` runs
//! both); otherwise this test skips itself (`docker_support::skip_unless_enabled`).

mod docker_support;

use std::time::Duration;

#[test]
fn deploy_routes_real_traffic_through_proxy() {
    if docker_support::skip_unless_enabled() {
        return;
    }

    docker_support::wait_for_vm1_ready(Duration::from_secs(60));

    let dir = tempfile::tempdir().expect("create tempdir");
    let project = "jijidockerdeploy";
    let config_path = docker_support::write_config_with_proxied_web_service(dir.path(), project);

    let setup = docker_support::run_jiji(&config_path, &["server", "setup", "-y"]);
    assert!(
        setup.status.success(),
        "jiji server setup failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&setup.stdout),
        String::from_utf8_lossy(&setup.stderr),
    );

    let deploy = docker_support::run_jiji(&config_path, &["deploy", "-y"]);
    assert!(
        deploy.status.success(),
        "jiji deploy failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&deploy.stdout),
        String::from_utf8_lossy(&deploy.stderr),
    );

    let body = docker_support::wait_for_http_ok(
        docker_support::PROXY_TEST_HOST,
        "/",
        Duration::from_secs(30),
    );
    assert!(
        body.contains("nginx"),
        "expected nginx's default page through jiji-proxy, got:\n{body}"
    );

    let remove = docker_support::run_jiji(&config_path, &["service", "remove", "-y", "-S", "web"]);
    assert!(
        remove.status.success(),
        "jiji service remove failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&remove.stdout),
        String::from_utf8_lossy(&remove.stderr),
    );

    let teardown = docker_support::run_jiji(&config_path, &["server", "teardown", "-y"]);
    assert!(
        teardown.status.success(),
        "jiji server teardown failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&teardown.stdout),
        String::from_utf8_lossy(&teardown.stderr),
    );
}

/// The domain comes from `.env`, then changes or disappears before the routes are removed.
#[test]
fn proxy_host_variable_routes_traffic_and_cleans_up_after_it_changes() {
    if docker_support::skip_unless_enabled() {
        return;
    }

    docker_support::wait_for_vm1_ready(Duration::from_secs(60));

    let dir = tempfile::tempdir().expect("create tempdir");
    let config_path =
        docker_support::write_config_with_proxied_web_service(dir.path(), "jijidockerhostvar");
    let config = std::fs::read_to_string(&config_path)
        .expect("read config")
        .replace(docker_support::PROXY_TEST_HOST, "DOMAIN_WEB");
    std::fs::write(&config_path, config).expect("write config");
    let env_path = dir.path().join(".env");
    let set_domain = |domain: &str| {
        std::fs::write(&env_path, format!("DOMAIN_WEB={domain}\n")).expect("write .env");
    };
    let run = |args: &[&str]| {
        let output = docker_support::run_jiji(&config_path, args);
        assert!(
            output.status.success(),
            "jiji {args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let removed_line = format!("proxy route '{}': removed", docker_support::PROXY_TEST_HOST);

    set_domain(docker_support::PROXY_TEST_HOST);
    run(&["server", "setup", "-y"]);
    run(&["deploy", "-y"]);
    docker_support::wait_for_http_ok(
        docker_support::PROXY_TEST_HOST,
        "/",
        Duration::from_secs(30),
    );

    set_domain("changed.jiji.test");
    let removed = run(&["service", "remove", "-y", "-S", "web"]);
    assert!(removed.contains(&removed_line), "{removed}");

    set_domain(docker_support::PROXY_TEST_HOST);
    run(&["deploy", "-y"]);
    std::fs::remove_file(&env_path).expect("remove .env");
    let torn_down = run(&["server", "teardown", "-y"]);
    assert!(torn_down.contains(&removed_line), "{torn_down}");
}
