//! Live tunnel sidecar coverage on Podman or Docker (WI#248, WI#592, WI#600,
//! WI#602, WI#603, WI#604, WI#614, WI#695, and WI#771).
//!
//! The lane is gated by LUNARWING_E2E_TUNNEL_TESTS=1 plus exactly one runtime
//! gate: LUNARWING_E2E_PODMAN_TESTS=1 or LUNARWING_E2E_DOCKER_TESTS=1 (the
//! same Docker flag the generic sandbox acceptance lane uses). Opening both
//! runtime gates is refused rather than guessed. LUNARWING_E2E_TUNNEL_RUNTIME
//! (`podman` or `docker`) must agree with the open gate when it is set.
//!
//! The detached-helper checks are gated on Podman in systemd service mode.
//! Rootless Podman leaves its network helpers (conmon, pasta) in the detached `run`
//! client's transient unit, so the unit stays loaded and can be observed.
//! Docker's `docker run -d` client leaves nothing in its unit, so on Docker no
//! unit outlives the client and the checks print a skip. On a host without
//! systemd service mode they also print a skip; set
//! LUNARWING_E2E_TUNNEL_REQUIRE_SYSTEMD=1 to turn a skip into a failure, which
//! is how a systemd-service-mode run proves the checks actually executed
//! (WI#771, WI#782).
//!
//! NetBird additionally requires LUNARWING_E2E_NETBIRD_TESTS=1, a real
//! management service, a reusable key file, and an image containing NetBird,
//! nftables, nc, wget, ping, and nslookup. Optional settings cover
//! management-server restart and an in-overlay DNS fixture. NetBird custom DNS
//! is rejected by the unit-level configuration gate.

use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use futures::FutureExt;
use lunarwing::sandbox::cli_runner::{CliRunner, ExecParams};
use lunarwing::sandbox::config::ResourceLimits;
use lunarwing::sandbox::{
    ContainerRuntime, SandboxConfig, SandboxError, SandboxManager, SandboxNetworkMode,
    SandboxPolicy, SandboxRuntime, TenantLogsMode, TunnelProvider, TunnelRunConfig, TunnelSidecar,
    TunnelSidecarConfig,
};
use secrecy::SecretString;

const E2E_IMAGE: &str = "localhost/lw-tunnel-e2e:latest";
const LABEL_SALT_FILE: &str = "lunarwing-sandbox-tunnel.salt";

/// Joined-run probe. The host-escape case resolves the runtime host alias
/// first (`host.containers.internal` on Podman, `host.docker.internal` on
/// Docker) and falls back to the uplink gateway, so the assertion is not
/// vacuous on a runtime whose alias is absent.
fn joined_probe() -> String {
    "cat /etc/resolv.conf; \
     ip -o link show wg0 >/dev/null && echo LUNARWING-TUNNEL-JOIN-OK; \
     wget -qO- -T 4 http://1.1.1.1/ >/dev/null 2>&1 && echo LUNARWING-TUNNEL-UPLINK-OPEN; \
     wget -qO- -T 3 http://169.254.169.254/ >/dev/null 2>&1 && echo LUNARWING-TUNNEL-METADATA-OPEN; \
     H=$(getent hosts host.containers.internal host.docker.internal 2>/dev/null | cut -d' ' -f1 | head -1); \
     [ -z \"$H\" ] && H=$(ip route show default 2>/dev/null | cut -d' ' -f3); \
     if [ -n \"$H\" ] && nc -z -w 2 \"$H\" 22 >/dev/null 2>&1; then echo LUNARWING-TUNNEL-HOST-OPEN; fi; \
     nslookup example.com 2>&1 || true; \
     nslookup example.com >/dev/null 2>&1 && echo LUNARWING-TUNNEL-DNS-OK; \
     true"
    .to_string()
}

fn gate_open(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

/// Runtime the lane drives. The tunnel gate plus exactly one runtime gate
/// opens the lane; anything else keeps it closed.
fn tunnel_runtime() -> ContainerRuntime {
    let podman = gate_open("LUNARWING_E2E_PODMAN_TESTS");
    let docker = gate_open("LUNARWING_E2E_DOCKER_TESTS");
    assert!(
        podman != docker,
        "open exactly one of LUNARWING_E2E_PODMAN_TESTS and LUNARWING_E2E_DOCKER_TESTS for the tunnel lane"
    );
    let gate_runtime = if docker {
        ContainerRuntime::Docker
    } else {
        ContainerRuntime::Podman
    };
    let Ok(selected) = std::env::var("LUNARWING_E2E_TUNNEL_RUNTIME") else {
        return gate_runtime;
    };
    let selected = match selected.trim().to_ascii_lowercase().as_str() {
        "" => return gate_runtime,
        "podman" => ContainerRuntime::Podman,
        "docker" => ContainerRuntime::Docker,
        other => panic!("LUNARWING_E2E_TUNNEL_RUNTIME must be `podman` or `docker`, not {other:?}"),
    };
    assert_eq!(
        selected, gate_runtime,
        "LUNARWING_E2E_TUNNEL_RUNTIME contradicts the open runtime gate"
    );
    selected
}

fn tunnel_sandbox_runtime() -> SandboxRuntime {
    match tunnel_runtime() {
        ContainerRuntime::Podman => SandboxRuntime::Podman,
        ContainerRuntime::Docker => SandboxRuntime::Docker,
    }
}

fn tunnel_lane_open() -> bool {
    if !gate_open("LUNARWING_E2E_TUNNEL_TESTS") {
        return false;
    }
    if !gate_open("LUNARWING_E2E_PODMAN_TESTS") && !gate_open("LUNARWING_E2E_DOCKER_TESTS") {
        return false;
    }
    let _ = tunnel_runtime();
    true
}

/// `LUNARWING_E2E_TUNNEL_REQUIRE_SYSTEMD=1` makes the detached-helper checks
/// fail instead of skip when the workload spawner does not use systemd
/// services.
fn systemd_required() -> bool {
    gate_open("LUNARWING_E2E_TUNNEL_REQUIRE_SYSTEMD")
}

async fn runtime_output(args: &[&str]) -> Result<Output, String> {
    tokio::process::Command::new(tunnel_runtime().binary())
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|error| error.to_string())
}

async fn runtime_success(args: &[&str]) -> Result<(), String> {
    let output = runtime_output(args).await?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{} {} failed: {}",
            tunnel_runtime().binary(),
            args.first().copied().unwrap_or("command"),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

async fn tunnel_image() -> Option<String> {
    if let Ok(image) = std::env::var("LUNARWING_E2E_TUNNEL_IMAGE") {
        return Some(image);
    }
    let exists = runtime_success(&["image", "inspect", E2E_IMAGE])
        .await
        .is_ok();
    if exists || build_tunnel_image().await {
        Some(E2E_IMAGE.to_string())
    } else {
        None
    }
}

async fn build_tunnel_image() -> bool {
    let dir = std::env::temp_dir().join(format!("lw-tunnel-e2e-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let containerfile = dir.join("Dockerfile");
    let alpine = std::env::var("LUNARWING_E2E_TUNNEL_BASE_IMAGE")
        .or_else(|_| std::env::var("LUNARWING_E2E_PODMAN_IMAGE"))
        .unwrap_or_else(|_| "quay.io/libpod/alpine:latest".to_string());
    let written = std::fs::write(
        &containerfile,
        format!("FROM {alpine}\nRUN apk add --no-cache bash iproute2 nftables wireguard-tools\n"),
    )
    .is_ok();
    if !written {
        return false;
    }
    let result = runtime_success(&["build", "-t", E2E_IMAGE, dir.to_string_lossy().as_ref()]).await;
    let _ = std::fs::remove_dir_all(&dir);
    result.is_ok()
}

async fn rotate_tunnel_image(image: &str) -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("lw-tunnel-rotate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let containerfile = dir.join("Dockerfile");
    std::fs::write(
        &containerfile,
        format!("FROM {image}\nRUN echo wi592 > /etc/lunarwing-image-rotation\n"),
    )
    .map_err(|error| error.to_string())?;
    let result = runtime_success(&["build", "-t", image, dir.to_string_lossy().as_ref()]).await;
    let _ = std::fs::remove_dir_all(&dir);
    result
}

async fn generate_wg_private_key(image: &str) -> Option<String> {
    let output = runtime_output(&["run", "--rm", image, "wg", "genkey"])
        .await
        .ok()?;
    let key = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !key.is_empty()).then_some(key)
}

async fn generate_wg_keypair(image: &str) -> Option<(String, String)> {
    let output = runtime_output(&[
        "run",
        "--rm",
        image,
        "sh",
        "-c",
        "key=$(wg genkey); pub=$(printf %s \"$key\" | wg pubkey); printf '%s\\n%s\\n' \"$pub\" \"$key\"",
    ])
    .await
    .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    let public = lines.next()?.trim().to_string();
    let private = lines.next()?.trim().to_string();
    (output.status.success() && !public.is_empty() && !private.is_empty())
        .then_some((private, public))
}

fn write_wireguard_config(workdir: &Path, private_key: &str) -> PathBuf {
    std::fs::create_dir_all(workdir).expect("workdir");
    let config = workdir.join("wg0.conf");
    std::fs::write(
        &config,
        format!("[Interface]\nPrivateKey = {private_key}\nAddress = 10.231.99.1/32\n"),
    )
    .expect("write config");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600))
            .expect("chmod 600");
    }
    config
}

fn private_runtime_dir(workdir: &Path) -> PathBuf {
    let runtime_dir = workdir.join("runtime");
    std::fs::create_dir_all(&runtime_dir).expect("runtime dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod 700");
    }
    runtime_dir
}

async fn tunnel_container_id(name: &str) -> Option<String> {
    let output = runtime_output(&["inspect", "--format", "{{.Id}}", name])
        .await
        .ok()?;
    let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !id.is_empty()).then_some(id)
}

async fn assert_no_unfiltered_sidecar(name: &str) -> Result<(), String> {
    if tunnel_container_id(name).await.is_none() {
        return Ok(());
    }
    let listed = runtime_success(&[
        "exec",
        name,
        "nft",
        "list",
        "table",
        "inet",
        "lunarwing_sandbox_egress",
    ])
    .await;
    listed.map_err(|_| format!("sidecar {name} is running without its firewall"))
}

async fn wait_container_absent(name: &str) -> Result<(), String> {
    for _ in 0..225 {
        if tunnel_container_id(name).await.is_none() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!(
        "sidecar {name} remained after cancelled-start cleanup"
    ))
}

/// Container names carrying one label. Sidecars carry
/// `lunarwing.sandbox-tunnel`; joined runs carry `lunarwing.sandbox`.
async fn labeled_containers(label: &str) -> Result<Vec<String>, String> {
    runtime_names(&[
        "ps",
        "-a",
        "--filter",
        &format!("label={label}"),
        "--format",
        "{{.Names}}",
    ])
    .await
}

async fn runtime_names(args: &[&str]) -> Result<Vec<String>, String> {
    let output = runtime_output(args).await?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// Sidecars and the joined runs that use them, each by its own label.
async fn tunnel_and_joined_containers() -> Result<Vec<String>, String> {
    let mut names = labeled_containers("lunarwing.sandbox-tunnel").await?;
    names.extend(labeled_containers("lunarwing.sandbox").await?);
    names.sort_unstable();
    names.dedup();
    Ok(names)
}

/// Names present before the lane are ignored. The diff cannot identify who
/// created a new container, so run serially in a store without a live daemon.
async fn leftover_baseline() -> Result<Vec<String>, String> {
    tunnel_and_joined_containers().await
}

fn containers_new_since(current: &[String], baseline: &[String]) -> Vec<String> {
    current
        .iter()
        .filter(|name| !baseline.contains(name))
        .cloned()
        .collect()
}

/// Fails if any labeled container not in the baseline remains.
async fn check_tunnel_containers_absent(context: &str, baseline: &[String]) -> Result<(), String> {
    for _ in 0..225 {
        let current = tunnel_and_joined_containers().await?;
        if containers_new_since(&current, baseline).is_empty() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let remaining = containers_new_since(&tunnel_and_joined_containers().await?, baseline);
    if remaining.is_empty() {
        return Ok(());
    }
    Err(format!(
        "tunnel containers remained after {context}: {}",
        remaining.join(", ")
    ))
}

/// Await fixture teardown before returning a failed check or propagating a
/// panic from a nested assertion. Never resume the body after catching a panic;
/// only the teardown uses the fixture handles afterwards.
async fn with_lane_cleanup<T>(
    body: impl Future<Output = Result<T, String>>,
    cleanup: impl Future<Output = Result<(), String>>,
) -> Result<T, String> {
    let outcome = AssertUnwindSafe(body).catch_unwind().await;
    let cleanup = cleanup.await;
    match (outcome, cleanup) {
        (Ok(result), Ok(())) => result,
        (Ok(Ok(_)), Err(error)) => Err(error),
        (Ok(Err(error)), Err(cleanup_error)) => {
            Err(format!("{error}\nteardown also failed: {cleanup_error}"))
        }
        (Err(panic), cleanup) => {
            if let Err(error) = cleanup {
                eprintln!("teardown also failed: {error}");
            }
            resume_unwind(panic);
        }
    }
}

async fn manager_command_error(
    manager: &SandboxManager,
    workdir: &Path,
) -> Result<(SandboxError, Duration), String> {
    let started = std::time::Instant::now();
    match manager.execute("true", workdir, HashMap::new()).await {
        Ok(output) => Err(format!(
            "dead peer unexpectedly ran the command: {}{}",
            output.stdout, output.stderr
        )),
        Err(error) => Ok((error, started.elapsed())),
    }
}

fn manager_with_sidecar(
    image: &str,
    config: &TunnelSidecarConfig,
    sidecar: TunnelSidecar,
) -> SandboxManager {
    SandboxManager::new_with_tunnel_sidecar(
        SandboxConfig {
            image: image.to_string(),
            runtime: tunnel_sandbox_runtime(),
            network: SandboxNetworkMode::Tunnel,
            tunnel: Some(config.clone()),
            protected_paths: Vec::new(),
            tenant_logs: TenantLogsMode::Off,
            ..SandboxConfig::default()
        },
        sidecar,
    )
}

/// True when the daemon's workload spawner runs in systemd service mode, so
/// the detached `run` client gets a transient unit.
async fn systemd_service_mode() -> bool {
    lunarwing::tools::process::workload_spawner()
        .await
        .uses_systemd_services()
}

fn detached_unit_checks_enabled(
    runtime: ContainerRuntime,
    service_mode: bool,
    required: bool,
) -> Result<bool, String> {
    let reason = match (runtime, service_mode) {
        (ContainerRuntime::Docker, _) => {
            "Docker's detached `run` client leaves no process in its transient unit"
        }
        (ContainerRuntime::Podman, false) => "the workload spawner is not in systemd service mode",
        (ContainerRuntime::Podman, true) => return Ok(true),
    };
    if required {
        return Err(format!(
            "LUNARWING_E2E_TUNNEL_REQUIRE_SYSTEMD=1 but the detached-unit checks cannot run: {reason}"
        ));
    }
    eprintln!("skipping detached-unit checks: {reason}");
    Ok(false)
}

/// Reject an impossible requirement before starting any fixtures.
async fn detached_unit_preflight() -> Result<bool, String> {
    let runtime = tunnel_runtime();
    let service_mode = runtime == ContainerRuntime::Podman && systemd_service_mode().await;
    detached_unit_checks_enabled(runtime, service_mode, systemd_required())
}

fn helper_unit_for(container_name: &str) -> Result<String, String> {
    let instance = container_name
        .strip_prefix("lunarwing-sandbox-tunnel-")
        .ok_or_else(|| {
            format!("expected an instance-specific sidecar name, got {container_name}")
        })?;
    Ok(format!("lunarwing-tunnel-{instance}.service"))
}

async fn user_unit_listing() -> Result<String, String> {
    let output = tokio::process::Command::new("systemctl")
        .args([
            "--user",
            "list-units",
            "--all",
            "--plain",
            "--no-legend",
            "--type=service",
            "--full",
        ])
        .output()
        .await
        .map_err(|error| format!("could not list systemd user units: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "systemd user-unit listing failed: {}",
            output.status
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn unit_is_listed(listing: &str, unit: &str) -> bool {
    listing
        .lines()
        .any(|line| line.split_whitespace().next() == Some(unit))
}

/// The helper unit must exist while the sidecar runs, otherwise the
/// "unit is gone afterwards" check proves nothing.
async fn check_detached_helper_used(container_name: &str) -> Result<(), String> {
    let unit = helper_unit_for(container_name)?;
    if !unit_is_listed(&user_unit_listing().await?, &unit) {
        return Err(format!(
            "the sidecar started without its helper unit {unit}"
        ));
    }
    Ok(())
}

async fn check_detached_helper_stopped(container_name: &str) -> Result<(), String> {
    let unit = helper_unit_for(container_name)?;
    if unit_is_listed(&user_unit_listing().await?, &unit) {
        return Err(format!("detached helper unit {unit} remains"));
    }
    // Rootless Podman leaves a conmon/pasta helper if the unit was only half
    // released. Only the Podman service-mode lanes reach here.
    let processes = std::fs::read_dir("/proc").map_err(|error| format!("read procfs: {error}"))?;
    for process in processes.flatten() {
        let path = process.path();
        if !path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().chars().all(|c| c.is_ascii_digit()))
        {
            continue;
        }
        let Ok(cmdline) = std::fs::read(path.join("cmdline")) else {
            continue;
        };
        let is_pasta = cmdline
            .split(|byte| *byte == 0)
            .next()
            .is_some_and(|program| program.ends_with(b"pasta"));
        if is_pasta
            && std::fs::read_to_string(path.join("cgroup"))
                .is_ok_and(|cgroup| cgroup.contains(&unit))
        {
            return Err(format!("pasta remains in {unit}: {}", path.display()));
        }
    }
    Ok(())
}

async fn verify_lane_teardown(
    context: &str,
    baseline: &[String],
    unit_sidecars: &[&str],
) -> Result<(), String> {
    let mut errors = Vec::new();
    for sidecar in unit_sidecars {
        if let Err(error) = check_detached_helper_stopped(sidecar).await {
            errors.push(error);
        }
    }
    if let Err(error) = check_tunnel_containers_absent(context, baseline).await {
        errors.push(error);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

async fn assert_firewall_listing(name: &str, allow_uplink_dns: bool) {
    let output = runtime_output(&[
        "exec",
        name,
        "nft",
        "list",
        "table",
        "inet",
        "lunarwing_sandbox_egress",
    ])
    .await
    .expect("nft listing");
    assert!(output.status.success());
    let listing = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "chain input {",
        "type filter hook input priority",
        "ct state established,related accept",
        "chain output {",
        "type filter hook output priority",
        "oifname \"wg0\" accept",
        "ip daddr 169.254.0.0/16 drop",
    ] {
        assert!(
            listing.contains(expected),
            "missing {expected:?} in:\n{listing}"
        );
    }
    assert!(
        listing.lines().map(str::trim).any(|line| {
            [
                "meta mark 0x00004c57 accept",
                "mark 0x00004c57 accept",
                "meta mark 0x4c57 accept",
                "mark 0x4c57 accept",
            ]
            .contains(&line)
        }),
        "missing exact WireGuard mark accept in:\n{listing}"
    );
    assert_eq!(listing.matches("policy drop;").count(), 2, "{listing}");
    let has_uplink_dns = listing.contains("dport 53") || listing.contains("dport domain");
    assert_eq!(
        has_uplink_dns, allow_uplink_dns,
        "unexpected DNS policy in:\n{listing}"
    );
}

async fn tamper_chain(name: &str, chain: &str, rule: &[&str]) -> Result<(), String> {
    let mut args = vec![
        "exec",
        name,
        "nft",
        "add",
        "rule",
        "inet",
        "lunarwing_sandbox_egress",
        chain,
    ];
    args.extend_from_slice(rule);
    runtime_success(&args).await
}

async fn sidecar_resolv_conf(sidecar: &TunnelSidecar) -> Result<String, String> {
    let output =
        runtime_output(&["exec", sidecar.container_name(), "cat", "/etc/resolv.conf"]).await?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn old_resolver_probe(resolv_conf: &str) -> String {
    resolv_conf
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            if parts.next() != Some("nameserver") {
                return None;
            }
            let resolver = parts.next()?.parse::<IpAddr>().ok()?;
            Some(format!(
                "nslookup example.com {resolver} >/dev/null 2>&1 && echo LUNARWING-OLD-RESOLVER-OPEN;"
            ))
        })
        .collect()
}

fn assert_read_only_resolver_mount(stdout: &str) {
    let options = stdout
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            if fields.nth(4) != Some("/etc/resolv.conf") {
                return None;
            }
            fields.next()
        })
        .expect("joined-run resolv.conf mountinfo");
    assert!(
        options.split(',').any(|option| option == "ro"),
        "resolver mount is not read-only: {options}"
    );
}

async fn assert_joined_run(
    sidecar: &TunnelSidecar,
    image: &str,
    workdir: &Path,
    dns: &[IpAddr],
) -> Result<(), String> {
    let sidecar_dns =
        runtime_output(&["exec", sidecar.container_name(), "nslookup", "example.com"]).await?;
    assert_eq!(
        sidecar_dns.status.success(),
        dns.is_empty(),
        "sidecar DNS does not match the uplink policy:\n{}{}",
        String::from_utf8_lossy(&sidecar_dns.stdout),
        String::from_utf8_lossy(&sidecar_dns.stderr)
    );
    let sidecar_conf = sidecar_resolv_conf(sidecar).await?;
    let old_resolver_probe = if dns.is_empty() {
        String::new()
    } else {
        for resolver in dns {
            assert!(!sidecar_conf.contains(&format!("nameserver {resolver}")));
        }
        let probe = old_resolver_probe(&sidecar_conf);
        assert!(!probe.is_empty(), "sidecar has no former resolver to probe");
        probe
    };
    let container_id = sidecar
        .ensure_healthy()
        .await
        .map_err(|error| error.to_string())?;
    let runner = CliRunner::detect(tunnel_sandbox_runtime(), image.to_string())
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(
        runner.runtime(),
        tunnel_runtime(),
        "the joined run must drive the lane's runtime, not a fallback"
    );
    let limits = ResourceLimits {
        timeout: Duration::from_secs(120),
        ..ResourceLimits::default()
    };
    let resolv_conf = sidecar
        .tunnel_resolv_conf()
        .map_err(|error| error.to_string())?;
    #[cfg(unix)]
    if let Some(path) = resolv_conf.as_deref() {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .expect("resolver metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644);
    }
    let command = format!(
        "{probe}\ncat /proc/self/mountinfo\n{old_resolver_probe}\ntrue",
        probe = joined_probe()
    );
    let output = runner
        .execute(ExecParams {
            command: &command,
            working_dir: workdir,
            policy: SandboxPolicy::ReadOnly,
            limits: &limits,
            env: &HashMap::new(),
            network: SandboxNetworkMode::Tunnel,
            proxy_port: 0,
            tunnel: Some(TunnelRunConfig {
                container_id: &container_id,
                dns,
                resolv_conf: resolv_conf.as_deref(),
            }),
            protected_paths: &[],
            tenant_logs: false,
        })
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(output.exit_code, 0, "{}{}", output.stdout, output.stderr);
    assert!(output.stdout.contains("LUNARWING-TUNNEL-JOIN-OK"));
    for open in [
        "LUNARWING-TUNNEL-UPLINK-OPEN",
        "LUNARWING-TUNNEL-METADATA-OPEN",
        "LUNARWING-TUNNEL-HOST-OPEN",
        "LUNARWING-OLD-RESOLVER-OPEN",
    ] {
        assert!(!output.stdout.contains(open), "uplink open: {open}");
    }
    if dns.is_empty() {
        assert!(
            output.stdout.contains("LUNARWING-TUNNEL-DNS-OK"),
            "default tunnel DNS failed:\n{}{}",
            output.stdout,
            output.stderr
        );
    } else {
        assert!(output.stdout.contains("# lunarwing-tunnel-dns"));
        assert_read_only_resolver_mount(&output.stdout);
        for resolver in dns {
            assert!(output.stdout.contains(&format!("nameserver {resolver}")));
        }
    }
    Ok(())
}

async fn recreate_and_verify(
    sidecar: &TunnelSidecar,
    previous_id: &str,
    allow_uplink_dns: bool,
) -> Result<String, String> {
    sidecar
        .ensure_started()
        .await
        .map_err(|error| error.to_string())?;
    let id = tunnel_container_id(sidecar.container_name())
        .await
        .ok_or("missing recreated container id")?;
    assert_ne!(previous_id, id);
    sidecar
        .ensure_healthy()
        .await
        .map_err(|error| error.to_string())?;
    assert_firewall_listing(sidecar.container_name(), allow_uplink_dns).await;
    Ok(id)
}

async fn exercise_sidecar(
    sidecar: &TunnelSidecar,
    image: &str,
    workdir: &Path,
    dns: &[IpAddr],
) -> Result<(), String> {
    sidecar
        .ensure_started()
        .await
        .map_err(|error| error.to_string())?;
    let name = sidecar.container_name();
    let first_id = tunnel_container_id(name)
        .await
        .ok_or("missing first container id")?;
    sidecar
        .ensure_started()
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(
        first_id,
        tunnel_container_id(name).await.unwrap_or_default()
    );
    sidecar
        .ensure_healthy()
        .await
        .map_err(|error| error.to_string())?;
    assert_firewall_listing(name, dns.is_empty()).await;
    assert_joined_run(sidecar, image, workdir, dns).await?;

    tamper_chain(name, "output", &["ip", "daddr", "1.1.1.1", "accept"]).await?;
    let error = sidecar
        .ensure_healthy()
        .await
        .expect_err("an altered output firewall must fail closed");
    assert_eq!(error.kind(), "sandbox_unavailable");
    let recreated_id = recreate_and_verify(sidecar, &first_id, dns.is_empty()).await?;

    tamper_chain(name, "input", &["iifname", "\"wg0\"", "accept"]).await?;
    let error = sidecar
        .ensure_healthy()
        .await
        .expect_err("an altered input firewall must fail closed");
    assert_eq!(error.kind(), "sandbox_unavailable");
    let clean_id = recreate_and_verify(sidecar, &recreated_id, dns.is_empty()).await?;
    assert_joined_run(sidecar, image, workdir, dns).await?;

    if image == E2E_IMAGE {
        rotate_tunnel_image(image).await?;
        let error = sidecar
            .ensure_healthy()
            .await
            .expect_err("an image-ID change must invalidate the old sidecar");
        assert!(
            error.to_string().contains("current configuration"),
            "image rotation failed for the wrong reason: {error}"
        );
        recreate_and_verify(sidecar, &clean_id, dns.is_empty()).await?;
    }
    Ok(())
}

fn complete_firewall_listing(listing: &str) -> bool {
    let required = [
        "chain input {",
        "type filter hook input priority",
        "ct state established,related accept",
        "chain output {",
        "type filter hook output priority",
        "oifname \"wg0\" accept",
        "ip daddr 169.254.0.0/16 drop",
    ];
    let has_dns = listing.contains("dport 53") || listing.contains("dport domain");
    let has_mark = [
        "meta mark 0x00004c57 accept",
        "mark 0x00004c57 accept",
        "meta mark 0x4c57 accept",
        "mark 0x4c57 accept",
    ]
    .into_iter()
    .any(|mark| listing.contains(mark));
    required.iter().all(|line| listing.contains(line))
        && listing.matches("policy drop;").count() == 2
        && has_mark
        && has_dns
}

async fn monitor_stable_firewall(
    name: &str,
    done: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let mut verified: Option<String> = None;
    loop {
        if *done.borrow() {
            return verified
                .map(|_| ())
                .ok_or_else(|| "no complete firewall listing was observed".into());
        }
        let output = runtime_output(&[
            "exec",
            name,
            "nft",
            "list",
            "table",
            "inet",
            "lunarwing_sandbox_egress",
        ])
        .await?;
        if output.status.success() {
            let listing = String::from_utf8_lossy(&output.stdout).into_owned();
            if !complete_firewall_listing(&listing) {
                return Err(format!("partial firewall observed:\n{listing}"));
            }
            if verified
                .as_ref()
                .is_some_and(|previous| previous != &listing)
            {
                return Err("an already verified firewall was rewritten".into());
            }
            verified = Some(listing);
        } else if verified.is_some() {
            return Err("a verified firewall disappeared during concurrent starts".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn tunnel_concurrent_first_commands_keep_firewall_stable() {
    if !tunnel_lane_open() {
        eprintln!(
            "skipping: set LUNARWING_E2E_TUNNEL_TESTS=1 and one runtime gate \
             (LUNARWING_E2E_PODMAN_TESTS=1 or LUNARWING_E2E_DOCKER_TESTS=1)"
        );
        return;
    }
    let check_units = detached_unit_preflight()
        .await
        .expect("detached-unit prerequisites");
    let image = tunnel_image().await.expect("WireGuard-capable image");
    let baseline = leftover_baseline()
        .await
        .expect("tunnel container baseline");
    let private_key = generate_wg_private_key(&image)
        .await
        .expect("generate a WireGuard key");
    let scratch = tempfile::Builder::new()
        .prefix("lw-tunnel-race-")
        .tempdir()
        .expect("workdir");
    let workdir = scratch.path();
    let config = write_wireguard_config(workdir, &private_key);
    let tunnel_config = TunnelSidecarConfig {
        provider: TunnelProvider::Wireguard,
        image: Some(image.clone()),
        wireguard_config: Some(config),
        startup_timeout: Duration::from_secs(60),
        ..TunnelSidecarConfig::default()
    };
    let runtime_dir = private_runtime_dir(workdir);
    let sidecar = TunnelSidecar::for_instance_with_runtime_dir(
        tunnel_runtime(),
        tunnel_config.clone(),
        workdir,
        &runtime_dir,
    );
    let name = sidecar.container_name().to_string();
    let manager = manager_with_sidecar(&image, &tunnel_config, sidecar);
    let units = if check_units {
        vec![name.as_str()]
    } else {
        vec![]
    };
    with_lane_cleanup(
        async {
            let (done, monitor_done) = tokio::sync::watch::channel(false);
            let commands = async {
                let first = manager.execute("sleep 3; echo FIRST", workdir, HashMap::new());
                let second = manager.execute("echo SECOND", workdir, HashMap::new());
                let results = tokio::join!(first, second);
                let _ = done.send(true);
                results
            };
            // The monitor is not detached: a failed lane cannot leave it polling.
            let ((first, second), monitored) =
                tokio::join!(commands, monitor_stable_firewall(&name, monitor_done));
            let first =
                first.map_err(|error| format!("first concurrent sandbox command: {error}"))?;
            let second =
                second.map_err(|error| format!("second concurrent sandbox command: {error}"))?;
            assert_eq!(first.exit_code, 0, "{}{}", first.stdout, first.stderr);
            assert_eq!(second.exit_code, 0, "{}{}", second.stdout, second.stderr);
            assert!(first.stdout.contains("FIRST"));
            assert!(second.stdout.contains("SECOND"));
            monitored?;
            if check_units {
                check_detached_helper_used(&name).await?;
            }
            Ok(())
        },
        async {
            manager.shutdown().await;
            verify_lane_teardown("the concurrent-command lane", &baseline, &units).await
        },
    )
    .await
    .expect("firewall stayed complete and unchanged during concurrent first commands");
}

#[tokio::test]
async fn tunnel_sidecar_wireguard_lifecycle_and_join() {
    if !tunnel_lane_open() {
        eprintln!(
            "skipping: set LUNARWING_E2E_TUNNEL_TESTS=1 and one runtime gate \
             (LUNARWING_E2E_PODMAN_TESTS=1 or LUNARWING_E2E_DOCKER_TESTS=1)"
        );
        return;
    }
    let check_units = detached_unit_preflight()
        .await
        .expect("detached-unit prerequisites");
    let image = tunnel_image().await.expect("WireGuard-capable image");
    let baseline = leftover_baseline()
        .await
        .expect("tunnel container baseline");
    let private_key = generate_wg_private_key(&image)
        .await
        .expect("generate a WireGuard key");
    let scratch = tempfile::Builder::new()
        .prefix("lw-tunnel-join-")
        .tempdir()
        .expect("workdir");
    let workdir = scratch.path();
    let config = write_wireguard_config(workdir, &private_key);
    let tunnel_config = TunnelSidecarConfig {
        provider: TunnelProvider::Wireguard,
        image: Some(image.clone()),
        wireguard_config: Some(config),
        startup_timeout: Duration::from_secs(60),
        ..TunnelSidecarConfig::default()
    };
    let runtime_dir = private_runtime_dir(workdir);
    let sidecar = TunnelSidecar::for_instance_with_runtime_dir(
        tunnel_runtime(),
        tunnel_config.clone(),
        workdir,
        &runtime_dir,
    );
    let other_dir = workdir.join("other-instance");
    let other = TunnelSidecar::for_instance_with_runtime_dir(
        tunnel_runtime(),
        tunnel_config,
        &other_dir,
        &runtime_dir,
    );
    assert_ne!(sidecar.container_name(), other.container_name());
    let units = if check_units {
        vec![sidecar.container_name(), other.container_name()]
    } else {
        vec![]
    };
    let exercise = async {
        other
            .ensure_started()
            .await
            .map_err(|error| error.to_string())?;
        sidecar
            .ensure_started()
            .await
            .map_err(|error| error.to_string())?;
        sidecar
            .ensure_healthy()
            .await
            .map_err(|error| error.to_string())?;
        other
            .ensure_healthy()
            .await
            .map_err(|error| error.to_string())?;
        if check_units {
            check_detached_helper_used(other.container_name()).await?;
            check_detached_helper_used(sidecar.container_name()).await?;
        }
        other.stop().await;
        sidecar
            .ensure_healthy()
            .await
            .map_err(|error| error.to_string())?;
        exercise_sidecar(&sidecar, &image, workdir, &[]).await
    };
    with_lane_cleanup(exercise, async {
        sidecar.stop().await;
        other.stop().await;
        verify_lane_teardown("the WireGuard lifecycle lane", &baseline, &units).await
    })
    .await
    .expect("real WireGuard sidecar lifecycle and egress-only namespace");
}

#[tokio::test]
async fn tunnel_sidecar_custom_dns_closes_uplink() {
    if !tunnel_lane_open() {
        eprintln!(
            "skipping: set LUNARWING_E2E_TUNNEL_TESTS=1 and one runtime gate \
             (LUNARWING_E2E_PODMAN_TESTS=1 or LUNARWING_E2E_DOCKER_TESTS=1)"
        );
        return;
    }
    let image = tunnel_image().await.expect("WireGuard-capable image");
    let private_key = generate_wg_private_key(&image)
        .await
        .expect("generate a WireGuard key");
    let workdir = std::env::temp_dir().join(format!("lw-tunnel-dns-{}", std::process::id()));
    let config = write_wireguard_config(&workdir, &private_key);
    let dns = vec!["10.231.99.53".parse().unwrap()];
    let runtime_dir = private_runtime_dir(&workdir);
    let sidecar = TunnelSidecar::for_instance_with_runtime_dir(
        tunnel_runtime(),
        TunnelSidecarConfig {
            provider: TunnelProvider::Wireguard,
            image: Some(image.clone()),
            wireguard_config: Some(config),
            dns: dns.clone(),
            startup_timeout: Duration::from_secs(60),
            ..TunnelSidecarConfig::default()
        },
        &workdir,
        &runtime_dir,
    );
    with_lane_cleanup(exercise_sidecar(&sidecar, &image, &workdir, &dns), async {
        sidecar.stop().await;
        let _ = std::fs::remove_dir_all(&workdir);
        Ok(())
    })
    .await
    .expect("custom tunnel DNS must remove uplink DNS");
}

#[tokio::test]
async fn tunnel_sidecar_hostname_endpoint_reaches_handshake_gate() {
    if !tunnel_lane_open() {
        eprintln!(
            "skipping: set LUNARWING_E2E_TUNNEL_TESTS=1 and one runtime gate \
             (LUNARWING_E2E_PODMAN_TESTS=1 or LUNARWING_E2E_DOCKER_TESTS=1)"
        );
        return;
    }
    let image = tunnel_image().await.expect("WireGuard-capable image");
    let private_key = generate_wg_private_key(&image)
        .await
        .expect("generate a WireGuard key");
    let peer_key = generate_wg_private_key(&image)
        .await
        .expect("generate a peer key");
    let workdir = std::env::temp_dir().join(format!("lw-tunnel-peer-{}", std::process::id()));
    std::fs::create_dir_all(&workdir).expect("workdir");
    let config = workdir.join("wg0.conf");
    std::fs::write(
        &config,
        format!(
            "[Interface]\nPrivateKey = {private_key}\nAddress = 10.231.99.1/32\n\
             [Peer]\nPublicKey = {peer_key}\nEndpoint = localhost:51820\n\
             AllowedIPs = 10.231.99.2/32\nPersistentKeepalive = 25\n"
        ),
    )
    .expect("write peered config");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600))
            .expect("chmod 600");
    }
    let runtime_dir = private_runtime_dir(&workdir);
    let sidecar = TunnelSidecar::for_instance_with_runtime_dir(
        tunnel_runtime(),
        TunnelSidecarConfig {
            provider: TunnelProvider::Wireguard,
            image: Some(image),
            wireguard_config: Some(config),
            dns: vec!["10.231.99.53".parse().unwrap()],
            startup_timeout: Duration::from_secs(6),
            ..TunnelSidecarConfig::default()
        },
        &workdir,
        &runtime_dir,
    );
    let name = sidecar.container_name().to_string();
    let start = tokio::spawn({
        let sidecar = sidecar.clone();
        async move { sidecar.ensure_started().await }
    });
    let mut endpoint_visible = false;
    for _ in 0..30 {
        if start.is_finished() {
            break;
        }
        if let Ok(output) = runtime_output(&["exec", &name, "wg", "show", "wg0", "endpoints"]).await
            && output.status.success()
            && String::from_utf8_lossy(&output.stdout).contains("51820")
        {
            endpoint_visible = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let resolver_conf = runtime_output(&["exec", &name, "cat", "/etc/resolv.conf"]).await;
    let result = start.await;
    sidecar.stop().await;
    let _ = std::fs::remove_dir_all(&workdir);
    let error = result
        .expect("sidecar start task")
        .expect_err("an unreachable peer must fail the handshake gate");
    assert_eq!(error.kind(), "sandbox_unavailable");
    assert!(
        endpoint_visible,
        "wg-quick did not resolve the hostname endpoint and configure the peer"
    );
    let resolver_conf = resolver_conf.expect("read bootstrap resolvers");
    assert!(resolver_conf.status.success());
    assert!(!String::from_utf8_lossy(&resolver_conf.stdout).contains("10.231.99.53"));
}

async fn assert_cancelled_start_cleans_up(
    config: TunnelSidecarConfig,
    instance_dir: &Path,
) -> Result<(), String> {
    let runtime_dir = instance_dir.join("runtime");
    std::fs::create_dir_all(&runtime_dir).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| error.to_string())?;
    }
    let sidecar = TunnelSidecar::for_instance_with_runtime_dir(
        tunnel_runtime(),
        config,
        instance_dir,
        &runtime_dir,
    );
    let name = sidecar.container_name().to_string();
    let task_sidecar = sidecar.clone();
    let start = tokio::spawn(async move { task_sidecar.recover_for_run().await });
    let mut appeared = false;
    for _ in 0..75 {
        if start.is_finished() {
            break;
        }
        if tunnel_container_id(&name).await.is_some() {
            appeared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if !appeared {
        let outcome = start.await;
        sidecar.stop().await;
        return Err(format!(
            "sidecar did not appear before its start ended: {outcome:?}"
        ));
    }
    start.abort();
    let _ = start.await;
    let cleaned = wait_container_absent(&name).await;
    let cached_started = std::time::Instant::now();
    let cached = sidecar.recover_for_run().await;
    let cached_elapsed = cached_started.elapsed();
    sidecar.stop().await;
    cleaned?;
    let cached = cached.expect_err("the cancelled recovery must retain its failure");
    if cached_elapsed >= Duration::from_secs(1)
        || !cached.to_string().contains("previous recovery failed")
    {
        return Err(format!(
            "cancelled recovery did not use its recorded back-off ({cached_elapsed:?}): {cached}"
        ));
    }
    assert_no_unfiltered_sidecar(&name).await
}

#[tokio::test]
async fn tunnel_dead_peer_fails_fast_through_manager() {
    if !tunnel_lane_open() {
        eprintln!(
            "skipping: set LUNARWING_E2E_TUNNEL_TESTS=1 and one runtime gate \
             (LUNARWING_E2E_PODMAN_TESTS=1 or LUNARWING_E2E_DOCKER_TESTS=1)"
        );
        return;
    }
    let image = tunnel_image().await.expect("WireGuard-capable image");
    let private_key = generate_wg_private_key(&image)
        .await
        .expect("generate a WireGuard key");
    let peer_key = generate_wg_private_key(&image)
        .await
        .expect("generate a peer key");
    let workdir =
        std::env::temp_dir().join(format!("lw-tunnel-dead-manager-{}", std::process::id()));
    std::fs::create_dir_all(&workdir).expect("workdir");
    let config = workdir.join("wg0.conf");
    std::fs::write(
        &config,
        format!(
            "[Interface]\nPrivateKey = {private_key}\nAddress = 10.231.99.1/32\n\
             [ Peer ] # office\nPublicKey = {peer_key}\nEndpoint = localhost:51820\n\
             AllowedIPs = 10.231.99.2/32\nPersistentKeepalive = 25\n"
        ),
    )
    .expect("write peered config");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600))
            .expect("chmod 600");
    }
    let instance_dir = workdir.join("instance");
    let workspace = workdir.join("workspace");
    std::fs::create_dir_all(&instance_dir).expect("instance dir");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let runtime_dir = private_runtime_dir(&workdir);
    let tunnel_config = TunnelSidecarConfig {
        provider: TunnelProvider::Wireguard,
        image: Some(image.clone()),
        wireguard_config: Some(config),
        startup_timeout: Duration::from_secs(20),
        ..TunnelSidecarConfig::default()
    };
    let sidecar = TunnelSidecar::for_instance_with_runtime_dir(
        tunnel_runtime(),
        tunnel_config.clone(),
        &instance_dir,
        &runtime_dir,
    );
    let name = sidecar.container_name().to_string();
    let manager = SandboxManager::new_with_tunnel_sidecar(
        SandboxConfig {
            image,
            runtime: tunnel_sandbox_runtime(),
            network: SandboxNetworkMode::Tunnel,
            tunnel: Some(tunnel_config.clone()),
            protected_paths: Vec::new(),
            tenant_logs: TenantLogsMode::Off,
            ..SandboxConfig::default()
        },
        sidecar,
    );
    let exercise = async {
        let (first, first_elapsed) = manager_command_error(&manager, &workspace).await?;
        if first.kind() != "sandbox_unavailable" || !first.to_string().contains("handshake") {
            return Err(format!("first failure missed the handshake gate: {first}"));
        }
        if first_elapsed >= Duration::from_secs(60) {
            return Err(format!(
                "first failure exceeded the bounded recovery: {first_elapsed:?}"
            ));
        }
        assert_no_unfiltered_sidecar(&name).await?;

        let (second, second_elapsed) = manager_command_error(&manager, &workspace).await?;
        if second_elapsed >= Duration::from_secs(1) {
            return Err(format!("cached failure took too long: {second_elapsed:?}"));
        }
        if !second.to_string().contains("previous recovery failed") {
            return Err(format!("second failure did not use the back-off: {second}"));
        }

        tokio::time::sleep(Duration::from_secs(31)).await;
        let (third, third_elapsed) = manager_command_error(&manager, &workspace).await?;
        if third_elapsed < Duration::from_secs(1)
            || third.to_string().contains("previous recovery failed")
        {
            return Err(format!("post-back-off command did not retry: {third}"));
        }
        assert_no_unfiltered_sidecar(&name).await?;
        assert_cancelled_start_cleans_up(tunnel_config, &workdir.join("cancelled")).await
    };
    with_lane_cleanup(exercise, async {
        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&workdir);
        Ok(())
    })
    .await
    .expect("dead-peer manager recovery, back-off, retry, and cancelled-start cleanup");
}

async fn build_delayed_tunnel_image(base: &str) -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("lw-tunnel-slow-image-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let image = format!("localhost/lw-tunnel-slow-e2e:{}", std::process::id());
    let containerfile = format!(
        "FROM {base}\n\
         RUN WG_QUICK=\"$(command -v wg-quick)\" && \\\n\
             mv \"$WG_QUICK\" /usr/local/bin/wg-quick-real && \\\n\
             printf '#!/bin/sh\\nsleep 25\\nexec /usr/local/bin/wg-quick-real \"$@\"\\n' > \"$WG_QUICK\" && \\\n\
             chmod 0755 \"$WG_QUICK\"\n"
    );
    std::fs::write(dir.join("Dockerfile"), containerfile).map_err(|error| error.to_string())?;
    let result = runtime_success(&["build", "-t", &image, dir.to_string_lossy().as_ref()]).await;
    let _ = std::fs::remove_dir_all(&dir);
    result.map(|()| image)
}

#[tokio::test]
async fn tunnel_cold_start_uses_the_configured_provider_budget() {
    if !tunnel_lane_open() {
        eprintln!(
            "skipping: set LUNARWING_E2E_TUNNEL_TESTS=1 and one runtime gate \
             (LUNARWING_E2E_PODMAN_TESTS=1 or LUNARWING_E2E_DOCKER_TESTS=1)"
        );
        return;
    }
    let sandbox_image = tunnel_image().await.expect("WireGuard-capable image");
    let private_key = generate_wg_private_key(&sandbox_image)
        .await
        .expect("generate a WireGuard key");
    let workdir = std::env::temp_dir().join(format!("lw-tunnel-slow-start-{}", std::process::id()));
    let instance_dir = workdir.join("instance");
    let workspace = workdir.join("workspace");
    let runtime_dir = workdir.join("runtime");
    std::fs::create_dir_all(&instance_dir).expect("instance dir");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&runtime_dir).expect("runtime dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod 700");
    }
    let config = write_wireguard_config(&workdir, &private_key);
    let delayed_image = build_delayed_tunnel_image(&sandbox_image)
        .await
        .expect("build delayed provider image");
    let tunnel_config = TunnelSidecarConfig {
        provider: TunnelProvider::Wireguard,
        image: Some(delayed_image.clone()),
        wireguard_config: Some(config),
        startup_timeout: Duration::from_secs(35),
        ..TunnelSidecarConfig::default()
    };
    let sidecar = TunnelSidecar::for_instance_with_runtime_dir(
        tunnel_runtime(),
        tunnel_config.clone(),
        &instance_dir,
        &runtime_dir,
    );
    let manager = SandboxManager::new_with_tunnel_sidecar(
        SandboxConfig {
            image: sandbox_image,
            runtime: tunnel_sandbox_runtime(),
            network: SandboxNetworkMode::Tunnel,
            tunnel: Some(tunnel_config),
            protected_paths: Vec::new(),
            tenant_logs: TenantLogsMode::Off,
            ..SandboxConfig::default()
        },
        sidecar,
    );
    let (output, elapsed) = with_lane_cleanup(
        async {
            let started = std::time::Instant::now();
            let output = manager
                .execute("true", &workspace, HashMap::new())
                .await
                .map_err(|error| error.to_string())?;
            Ok((output, started.elapsed()))
        },
        async {
            manager.shutdown().await;
            let image_result = runtime_success(&["image", "rm", "-f", &delayed_image]).await;
            let _ = std::fs::remove_dir_all(&workdir);
            image_result
        },
    )
    .await
    .expect("a provider taking about 25 seconds must start");
    assert_eq!(output.exit_code, 0, "{}{}", output.stdout, output.stderr);
    assert!(
        elapsed >= Duration::from_secs(20),
        "the delayed provider did not exercise the old 20s cap: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(45),
        "cold start did not retain its configured 35s budget: {elapsed:?}"
    );
}

struct TestPeerConfig<'a> {
    private_key: &'a str,
    address: &'a str,
    peer_public_key: &'a str,
    peer_address: &'a str,
    endpoint: Option<&'a str>,
    listen_port: Option<u16>,
}

fn write_test_peer_config(path: &Path, config: &TestPeerConfig<'_>) {
    let endpoint = config
        .endpoint
        .map(|value| format!("Endpoint = {value}\n"))
        .unwrap_or_default();
    let listen = config
        .listen_port
        .map(|port| format!("ListenPort = {port}\n"))
        .unwrap_or_default();
    std::fs::write(
        path,
        format!(
            "[Interface]\nPrivateKey = {}\nAddress = {}\n{listen}\n\
             [Peer]\nPublicKey = {}\n{endpoint}AllowedIPs = {}\nPersistentKeepalive = 1\n",
            config.private_key, config.address, config.peer_public_key, config.peer_address
        ),
    )
    .expect("write peer config");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod 600");
    }
}

async fn build_dual_peer_image(base: &str, peer_config: &Path) -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("lw-tunnel-dual-image-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let image = format!("localhost/lw-tunnel-dual-e2e:{}", std::process::id());
    std::fs::copy(peer_config, dir.join("wg1.conf")).map_err(|error| error.to_string())?;
    let wrapper = "#!/bin/sh\nset -eu\n\
         if [ \"${1:-}\" = up ] && [ \"${2:-}\" = /etc/wireguard/wg0.conf ]; then\n\
             /usr/local/bin/wg-quick-real up /etc/wireguard/wg0.conf\n\
             sleep 10\n\
             if [ ! -e /tmp/lunarwing-peer-disabled ]; then\n\
                 /usr/local/bin/wg-quick-real up /etc/wireguard/wg1.conf\n\
             fi\n\
             exit 0\n\
         fi\n\
         exec /usr/local/bin/wg-quick-real \"$@\"\n";
    std::fs::write(dir.join("wg-quick"), wrapper).map_err(|error| error.to_string())?;
    let containerfile = format!(
        "FROM {base}\n\
         COPY wg1.conf /etc/wireguard/wg1.conf\n\
         COPY wg-quick /usr/local/bin/lunarwing-wg-quick\n\
         RUN WG_QUICK=\"$(command -v wg-quick)\" && \\\n\
             mv \"$WG_QUICK\" /usr/local/bin/wg-quick-real && \\\n\
             cp /usr/local/bin/lunarwing-wg-quick \"$WG_QUICK\" && \\\n\
             chmod 0755 \"$WG_QUICK\" && chmod 0600 /etc/wireguard/wg1.conf\n"
    );
    std::fs::write(dir.join("Dockerfile"), containerfile).map_err(|error| error.to_string())?;
    let result = runtime_success(&["build", "-t", &image, dir.to_string_lossy().as_ref()]).await;
    let _ = std::fs::remove_dir_all(&dir);
    result.map(|()| image)
}

async fn disable_recreated_peer(
    name: &str,
    previous_id: &str,
    peer_public: &str,
) -> Result<(), String> {
    for _ in 0..300 {
        if tunnel_container_id(name)
            .await
            .is_some_and(|id| id != previous_id)
            && runtime_success(&["exec", name, "touch", "/tmp/lunarwing-peer-disabled"])
                .await
                .is_ok()
            && runtime_success(&[
                "exec",
                name,
                "wg",
                "set",
                "wg0",
                "peer",
                peer_public,
                "endpoint",
                "127.0.0.1:9",
            ])
            .await
            .is_ok()
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err("could not disable the recreated sidecar's peer".into())
}

async fn wait_for_stale_handshake(sidecar: &TunnelSidecar) -> Result<(), String> {
    for _ in 0..100 {
        match sidecar.ensure_healthy().await {
            Ok(_) => tokio::time::sleep(Duration::from_secs(2)).await,
            Err(error) if error.to_string().contains("liveness budget") => return Ok(()),
            Err(error) => return Err(format!("unexpected health failure: {error}")),
        }
    }
    Err("the dead peer's handshake did not age out".into())
}

fn write_live_peer_configs(
    workdir: &Path,
    primary_private: &str,
    primary_public: &str,
    peer_private: &str,
    peer_public: &str,
) -> (PathBuf, PathBuf) {
    let primary_config = workdir.join("wg0.conf");
    let peer_config = workdir.join("peer.conf");
    write_test_peer_config(
        &primary_config,
        &TestPeerConfig {
            private_key: primary_private,
            address: "10.231.100.1/32",
            peer_public_key: peer_public,
            peer_address: "10.231.100.2/32",
            endpoint: Some("127.0.0.1:51821"),
            listen_port: Some(51820),
        },
    );
    write_test_peer_config(
        &peer_config,
        &TestPeerConfig {
            private_key: peer_private,
            address: "10.231.100.2/32",
            peer_public_key: primary_public,
            peer_address: "10.231.100.1/32",
            endpoint: Some("127.0.0.1:51820"),
            listen_port: Some(51821),
        },
    );
    (primary_config, peer_config)
}

#[tokio::test]
async fn tunnel_healthy_peer_death_uses_bounded_reprobe() {
    if !tunnel_lane_open() {
        eprintln!(
            "skipping: set LUNARWING_E2E_TUNNEL_TESTS=1 and one runtime gate \
             (LUNARWING_E2E_PODMAN_TESTS=1 or LUNARWING_E2E_DOCKER_TESTS=1)"
        );
        return;
    }
    let image = tunnel_image().await.expect("WireGuard-capable image");
    let (primary_private, primary_public) =
        generate_wg_keypair(&image).await.expect("primary keypair");
    let (peer_private, peer_public) = generate_wg_keypair(&image).await.expect("peer keypair");
    let workdir = std::env::temp_dir().join(format!("lw-tunnel-live-peer-{}", std::process::id()));
    std::fs::create_dir_all(&workdir).expect("workdir");
    let (primary_config, peer_config) = write_live_peer_configs(
        &workdir,
        &primary_private,
        &primary_public,
        &peer_private,
        &peer_public,
    );
    let dual_image = build_dual_peer_image(&image, &peer_config)
        .await
        .expect("build dual-peer image");
    let runtime_dir = private_runtime_dir(&workdir);
    let tunnel_config = TunnelSidecarConfig {
        provider: TunnelProvider::Wireguard,
        image: Some(dual_image.clone()),
        wireguard_config: Some(primary_config),
        startup_timeout: Duration::from_secs(45),
        ..TunnelSidecarConfig::default()
    };
    let sidecar = TunnelSidecar::for_instance_with_runtime_dir(
        tunnel_runtime(),
        tunnel_config.clone(),
        &workdir,
        &runtime_dir,
    );
    let name = sidecar.container_name().to_string();
    let manager = manager_with_sidecar(&image, &tunnel_config, sidecar.clone());
    let exercise = async {
        sidecar
            .ensure_started()
            .await
            .map_err(|error| error.to_string())?;
        let previous_id = sidecar
            .ensure_healthy()
            .await
            .map_err(|error| error.to_string())?;
        let output = manager
            .execute("true", &workdir, HashMap::new())
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(output.exit_code, 0, "{}{}", output.stdout, output.stderr);

        runtime_success(&["exec", &name, "wg-quick", "down", "/etc/wireguard/wg1.conf"]).await?;
        runtime_success(&[
            "exec",
            &name,
            "wg",
            "set",
            "wg0",
            "peer",
            &peer_public,
            "endpoint",
            "127.0.0.1:9",
        ])
        .await?;
        wait_for_stale_handshake(&sidecar).await?;
        let command = manager_command_error(&manager, &workdir);
        let disable = disable_recreated_peer(&name, &previous_id, &peer_public);
        let (command, disabled) = tokio::join!(command, disable);
        disabled?;
        let (first, elapsed) = command.map_err(|error| format!("post-death recovery: {error}"))?;
        if elapsed < Duration::from_secs(6) || elapsed >= Duration::from_secs(60) {
            return Err(format!(
                "recovery did not exercise the bounded re-probe: {elapsed:?}"
            ));
        }
        if !first.to_string().contains("20s per-run cap") {
            return Err(format!("recovery missed the fresh-provider cap: {first}"));
        }
        assert_no_unfiltered_sidecar(&name).await?;
        let (_, cached_elapsed) = manager_command_error(&manager, &workdir)
            .await
            .map_err(|error| format!("cached peer-death command: {error}"))?;
        if cached_elapsed >= Duration::from_secs(1) {
            return Err(format!(
                "cached peer-death failure took too long: {cached_elapsed:?}"
            ));
        }
        Ok(())
    };
    with_lane_cleanup(exercise, async {
        manager.shutdown().await;
        let image_result = runtime_success(&["image", "rm", "-f", &dual_image]).await;
        let _ = std::fs::remove_dir_all(&workdir);
        image_result
    })
    .await
    .expect("a real handshake followed by peer death must fail through bounded recovery");
}

fn required_env(name: &str) -> Result<String, String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("{name} is required for the NetBird live lane"))
}

fn required_netbird_setup_key() -> Result<String, String> {
    let path = required_env("LUNARWING_E2E_NETBIRD_SETUP_KEY_FILE")?;
    let key = std::fs::read_to_string(path)
        .map_err(|error| format!("could not read the NetBird setup-key file: {error}"))?;
    let key = key.trim();
    if key.is_empty() || key.contains(char::is_whitespace) {
        return Err("the NetBird setup-key file must contain one token".into());
    }
    Ok(key.to_string())
}

async fn netbird_ipv4(container: &str) -> Result<IpAddr, String> {
    let output = runtime_output(&["exec", container, "netbird", "status", "--ipv4"]).await?;
    if !output.status.success() {
        return Err("netbird status --ipv4 failed".into());
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .map_err(|_| "NetBird returned an invalid overlay IPv4 address".to_string())
}

async fn wait_netbird_ready(container: &str) -> Result<(), String> {
    for _ in 0..60 {
        if runtime_success(&["exec", container, "netbird", "status", "--check", "startup"])
            .await
            .is_ok()
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Err("NetBird did not become ready".into())
}

fn write_peer_env_file(
    workdir: &Path,
    url: &str,
    key: &str,
    mlkem: &MlkemMode,
) -> Result<PathBuf, String> {
    let path = workdir.join("peer.env");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .map_err(|error| format!("could not create the peer env file: {error}"))?;
    // The plain peer is the second endpoint for the compatible-pair case, so
    // it runs the same requested mode as the sidecar. With ML-KEM unset the
    // file stays byte-identical to the default lane.
    let mlkem_env = if mlkem.enabled {
        format!(
            "NB_ENABLE_PQ_MLKEM=true\nNB_PQ_MLKEM_STRICT={}\n",
            mlkem.strict
        )
    } else {
        String::new()
    };
    std::io::Write::write_all(
        &mut file,
        format!(
            "NB_MANAGEMENT_URL={url}\nNB_SETUP_KEY={key}\nNB_LOG_FILE=console\nNB_DISABLE_FIREWALL=true\n\
             {mlkem_env}"
        )
        .as_bytes(),
    )
    .map_err(|error| format!("could not write the peer env file: {error}"))?;
    Ok(path)
}

async fn start_plain_netbird_peer(image: &str, name: &str, env_file: &Path) -> Result<(), String> {
    let env_file = env_file.to_string_lossy().into_owned();
    let state_volume = format!("{name}:/var/lib/netbird");
    let started = runtime_success(&[
        "run",
        "-d",
        "--rm",
        "--name",
        name,
        "--cap-drop",
        "ALL",
        "--cap-add",
        "NET_ADMIN",
        "--cap-add",
        "NET_RAW",
        "--cap-add",
        "NET_BIND_SERVICE",
        "--security-opt=no-new-privileges",
        "--read-only",
        "--tmpfs",
        "/tmp:size=16m",
        "--tmpfs",
        "/run:size=16m",
        "--device",
        "/dev/net/tun",
        "-v",
        &state_volume,
        "--env-file",
        &env_file,
        image,
    ])
    .await;
    let _ = std::fs::remove_file(&env_file);
    started?;
    wait_netbird_ready(name).await
}

async fn netbird_status_detail(container: &str) -> Result<String, String> {
    let output = runtime_output(&["exec", container, "netbird", "status", "-d"]).await?;
    if !output.status.success() {
        return Err("netbird status -d failed".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn status_has_connected_peer(status: &str, ip: IpAddr) -> bool {
    let ip = ip.to_string();
    status.split("\n\n").any(|block| {
        block.contains(&ip)
            && block.lines().any(|line| {
                let line = line.trim_start();
                line.starts_with("Status:") && line.contains("Connected")
            })
    })
}

/// Requested ML-KEM mode for the sidecar and the lane's plain peer. Unset
/// keeps the default-off lane unchanged; the sidecar's own
/// `verify_netbird_mlkem` still has to confirm the mode it was given.
struct MlkemMode {
    enabled: bool,
    strict: bool,
}

/// `LUNARWING_E2E_NETBIRD_MLKEM` accepts `1`/`true` (permissive) and
/// `LUNARWING_E2E_NETBIRD_MLKEM_STRICT` accepts `strict`, `1` or `true`.
/// A strict request implies enabled, because the sidecar rejects strict
/// without enable. Anything else leaves ML-KEM off.
fn mlkem_mode_from(enabled: &str, strict: &str) -> MlkemMode {
    let flag = |value: &str| value == "1" || value.eq_ignore_ascii_case("true");
    let strict = flag(strict) || strict.eq_ignore_ascii_case("strict");
    MlkemMode {
        enabled: flag(enabled) || strict,
        strict,
    }
}

fn mlkem_mode_from_env() -> MlkemMode {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    mlkem_mode_from(
        &var("LUNARWING_E2E_NETBIRD_MLKEM"),
        &var("LUNARWING_E2E_NETBIRD_MLKEM_STRICT"),
    )
}

/// The identified peer's `quantumResistance` as this endpoint reports it.
/// `None` means the field was absent or not a boolean, which the record must
/// report as unknown rather than as `false`.
fn peer_quantum_resistance(status: &serde_json::Value, ip: IpAddr) -> Option<bool> {
    status
        .get("peers")?
        .get("details")?
        .as_array()?
        .iter()
        .find(|peer| {
            peer.get("netbirdIp")
                .and_then(serde_json::Value::as_str)
                .and_then(|value| value.parse::<IpAddr>().ok())
                == Some(ip)
        })?
        .get("quantumResistance")?
        .as_bool()
}

async fn netbird_status_json(container: &str) -> Result<serde_json::Value, String> {
    let output = runtime_output(&["exec", container, "netbird", "status", "--json"]).await?;
    if !output.status.success() {
        return Err("netbird status --json failed".into());
    }
    serde_json::from_slice(&output.stdout).map_err(|_| "netbird status --json was not JSON".into())
}

/// Print the identified peer's `quantumResistance` from both ends plus each
/// end's local `mlkemEnabled`/`mlkemStrict`, kept separate from the gateway
/// host summary. Unavailable peer evidence prints `unknown`.
async fn report_peer_quantum_resistance(primary: &str, peer: &str, peer_ip: IpAddr) {
    let label = |value: Option<bool>| match value {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    };
    let primary_ip = netbird_ipv4(primary).await.ok();
    let primary_status = netbird_status_json(primary).await.ok();
    let peer_status = netbird_status_json(peer).await.ok();
    let peer_side = primary_status
        .as_ref()
        .and_then(|status| peer_quantum_resistance(status, peer_ip));
    let primary_side = match (peer_status.as_ref(), primary_ip) {
        (Some(status), Some(ip)) => peer_quantum_resistance(status, ip),
        _ => None,
    };
    let local = |status: &Option<serde_json::Value>, key: &str| {
        status
            .as_ref()
            .and_then(|status| status.get(key))
            .and_then(serde_json::Value::as_bool)
    };
    eprintln!(
        "LUNARWING-NETBIRD-PEER-QUANTUM sidecar_view={} peer_view={} \
         sidecar_mlkem_enabled={} sidecar_mlkem_strict={} peer_mlkem_enabled={} peer_mlkem_strict={}",
        label(peer_side),
        label(primary_side),
        label(local(&primary_status, "mlkemEnabled")),
        label(local(&primary_status, "mlkemStrict")),
        label(local(&peer_status, "mlkemEnabled")),
        label(local(&peer_status, "mlkemStrict")),
    );
}

/// Reject a recovery check whose kill failed. The original sidecar is still
/// running in that case, so a healthy lookup afterwards does not demonstrate
/// that `container_for_run` replaced anything.
fn recovery_replacement_error(kill_error: &str, lookup_error: Option<String>) -> String {
    let mut error = format!(
        "the sidecar kill failed, so a healthy lookup cannot prove replacement: {kill_error}"
    );
    if let Some(lookup_error) = lookup_error {
        error.push('\n');
        error.push_str("the replacement lookup also failed: ");
        error.push_str(&lookup_error);
    }
    error
}

/// The per-run recovery decision for one kill/lookup pair. Replacement is
/// credited only when the kill succeeded and the lookup that followed
/// returned a healthy sidecar, so a restored lookup-only return fails the
/// decision test below.
fn recovery_replacement_outcome(
    kill: Result<(), String>,
    lookup: Result<String, String>,
) -> Result<(), String> {
    match (kill, lookup) {
        (Ok(()), Ok(_)) => Ok(()),
        (Err(kill_error), lookup) => Err(recovery_replacement_error(&kill_error, lookup.err())),
        (Ok(()), Err(lookup_error)) => Err(lookup_error),
    }
}

#[test]
fn netbird_peer_status_requires_the_same_peer_block() {
    let ip: IpAddr = "100.64.0.2".parse().unwrap();
    assert!(status_has_connected_peer(
        "Peers:\n  IP: 100.64.0.2\n  Status: Connected\n",
        ip
    ));
    assert!(!status_has_connected_peer(
        "Peers:\n  IP: 100.64.0.2\n\nManagement:\n  Status: Connected\n",
        ip
    ));
}

#[test]
fn a_failed_kill_cannot_credit_recovery_replacement() {
    let healthy = recovery_replacement_error("podman kill failed: no such container", None);
    assert!(healthy.contains("cannot prove replacement"));
    assert!(healthy.contains("no such container"));
    assert!(!healthy.contains("replacement lookup also failed"));

    let both = recovery_replacement_error(
        "podman kill failed: no such container",
        Some("sidecar unavailable".to_string()),
    );
    assert!(both.contains("cannot prove replacement"));
    assert!(both.contains("replacement lookup also failed"));
    assert!(both.contains("sidecar unavailable"));
}

/// Crucible's review 39689: the formatter test above still passes when the
/// lane's lookup-only return is restored, so exercise the decision itself for
/// all four kill/lookup pairs.
#[test]
fn recovery_replacement_outcome_credits_only_a_successful_kill_and_lookup() {
    let kill_error = "podman kill failed: no such container".to_string();
    let lookup_error = "sidecar unavailable".to_string();
    let healthy = "container-id".to_string();

    let credited = recovery_replacement_outcome(Ok(()), Ok(healthy.clone()));
    assert_eq!(credited, Ok(()));

    // The regression crucible flagged: a failed kill followed by a healthy
    // lookup must fail, even though the lookup alone looks successful.
    let kill_failed = recovery_replacement_outcome(Err(kill_error.clone()), Ok(healthy.clone()));
    let kill_failed = kill_failed.expect_err("a failed kill must not credit replacement");
    assert!(kill_failed.contains("cannot prove replacement"));
    assert!(kill_failed.contains("no such container"));
    assert!(!kill_failed.contains("replacement lookup also failed"));

    let both_failed =
        recovery_replacement_outcome(Err(kill_error.clone()), Err(lookup_error.clone()))
            .expect_err("a failed kill and a failed lookup must not credit replacement");
    assert!(both_failed.contains("cannot prove replacement"));
    assert!(both_failed.contains("replacement lookup also failed"));
    assert!(both_failed.contains("sidecar unavailable"));

    let lookup_failed = recovery_replacement_outcome(Ok(()), Err(lookup_error.clone()))
        .expect_err("a failed lookup must not credit replacement");
    assert_eq!(lookup_failed, lookup_error);
    assert!(!lookup_failed.contains("cannot prove replacement"));
}

#[test]
fn mlkem_mode_defaults_off_and_accepts_permissive_and_strict() {
    let off = mlkem_mode_from("", "");
    assert!(!off.enabled, "an unset lane must keep ML-KEM off");
    assert!(!off.strict);

    let permissive = mlkem_mode_from("1", "");
    assert!(permissive.enabled);
    assert!(!permissive.strict, "permissive must not imply strict");

    for strict_value in ["strict", "1", "true", "TRUE"] {
        let strict = mlkem_mode_from("", strict_value);
        assert!(strict.enabled, "{strict_value} must enable ML-KEM");
        assert!(strict.strict, "{strict_value} must select strict mode");
    }

    let both = mlkem_mode_from("true", "true");
    assert!(both.enabled && both.strict);

    // A strict request without the enable flag must not silently downgrade.
    let strict_only = mlkem_mode_from("true", "strict");
    assert!(strict_only.enabled && strict_only.strict);
}

#[test]
fn peer_quantum_resistance_reports_the_identified_peer_and_unknown_evidence() {
    let ip: IpAddr = "100.64.0.2".parse().unwrap();
    let other: IpAddr = "100.64.0.9".parse().unwrap();
    let status = serde_json::json!({
        "peers": {"details": [
            {"netbirdIp": "100.64.0.9", "status": "Connected", "quantumResistance": false},
            {"netbirdIp": "100.64.0.2", "status": "Connected", "quantumResistance": true},
        ]}
    });
    assert_eq!(peer_quantum_resistance(&status, ip), Some(true));
    assert_eq!(peer_quantum_resistance(&status, other), Some(false));

    // A pending strict exchange reports false, not unknown.
    let pending = serde_json::json!({
        "peers": {"details": [{"netbirdIp": "100.64.0.2", "quantumResistance": false}]}
    });
    assert_eq!(peer_quantum_resistance(&pending, ip), Some(false));

    // Absent, non-boolean, unknown-peer and malformed evidence stay unknown.
    let absent = serde_json::json!({"peers": {"details": [{"netbirdIp": "100.64.0.2"}]}});
    assert_eq!(peer_quantum_resistance(&absent, ip), None);
    let stringly = serde_json::json!({
        "peers": {"details": [{"netbirdIp": "100.64.0.2", "quantumResistance": "true"}]}
    });
    assert_eq!(peer_quantum_resistance(&stringly, ip), None);
    let unlisted: IpAddr = "100.64.0.3".parse().unwrap();
    assert_eq!(peer_quantum_resistance(&status, unlisted), None);
    assert_eq!(peer_quantum_resistance(&serde_json::json!({}), ip), None);
    assert_eq!(
        peer_quantum_resistance(&serde_json::json!({"peers": {"details": "nope"}}), ip),
        None
    );
}

#[test]
fn leftover_check_ignores_only_baseline_names() {
    let baseline = vec![
        "lunarwing-sandbox-tunnel-other".to_string(),
        "lunarwing-sandbox-other-run".to_string(),
    ];
    let current = vec![
        "lunarwing-sandbox-other-run".to_string(),
        "lunarwing-sandbox-tunnel-other".to_string(),
    ];
    assert!(containers_new_since(&current, &baseline).is_empty());

    let mut leaked = current.clone();
    leaked.push("lunarwing-sandbox-tunnel-lane".to_string());
    leaked.push("lunarwing-sandbox-lane-run".to_string());
    leaked.push("lunarwing-sandbox-concurrent-run".to_string());
    assert_eq!(
        containers_new_since(&leaked, &baseline),
        vec![
            "lunarwing-sandbox-tunnel-lane".to_string(),
            "lunarwing-sandbox-lane-run".to_string(),
            "lunarwing-sandbox-concurrent-run".to_string(),
        ]
    );
}

#[test]
fn detached_unit_requirements_reject_unsupported_lanes() {
    use ContainerRuntime::{Docker, Podman};

    assert!(detached_unit_checks_enabled(Podman, true, true).unwrap());
    assert!(!detached_unit_checks_enabled(Podman, false, false).unwrap());
    assert!(!detached_unit_checks_enabled(Docker, true, false).unwrap());
    assert!(
        detached_unit_checks_enabled(Podman, false, true)
            .unwrap_err()
            .contains("not in systemd service mode")
    );
    assert!(
        detached_unit_checks_enabled(Docker, true, true)
            .unwrap_err()
            .contains("Docker")
    );
}

#[test]
fn detached_unit_listing_matches_an_exact_service_name() {
    let unit = helper_unit_for("lunarwing-sandbox-tunnel-fixture").unwrap();
    assert_eq!(unit, "lunarwing-tunnel-fixture.service");
    assert!(unit_is_listed(
        "lunarwing-tunnel-fixture.service loaded inactive dead\n",
        &unit
    ));
    assert!(!unit_is_listed(
        "other-lunarwing-tunnel-fixture.service loaded active running\n",
        &unit
    ));
}

#[tokio::test]
async fn failed_lane_check_still_awaits_teardown_and_reports_both_errors() {
    let mut cleaned = false;
    let result: Result<(), String> =
        with_lane_cleanup(async { Err("helper unit was not present".into()) }, async {
            tokio::task::yield_now().await;
            cleaned = true;
            Err("a test container remained".into())
        })
        .await;
    assert!(cleaned);
    assert_eq!(
        result.unwrap_err(),
        "helper unit was not present\nteardown also failed: a test container remained"
    );
}

#[tokio::test]
async fn panicking_lane_still_awaits_teardown_before_resuming_unwind() {
    let mut cleaned = false;
    let result: Result<Result<(), String>, _> = AssertUnwindSafe(with_lane_cleanup(
        async {
            panic!("fixture assertion failed");
        },
        async {
            tokio::task::yield_now().await;
            cleaned = true;
            Ok(())
        },
    ))
    .catch_unwind()
    .await;
    assert!(cleaned);
    let panic = result.expect_err("the test assertion must still fail the lane");
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"fixture assertion failed")
    );
}

async fn assert_netbird_peers_connected(primary: &str, peer: &str) -> Result<(), String> {
    for _ in 0..30 {
        let primary_ip = netbird_ipv4(primary).await?;
        let peer_ip = netbird_ipv4(peer).await?;
        let _ = runtime_success(&[
            "exec",
            primary,
            "ping",
            "-c",
            "1",
            "-W",
            "1",
            &peer_ip.to_string(),
        ])
        .await;
        let _ = runtime_success(&[
            "exec",
            peer,
            "ping",
            "-c",
            "1",
            "-W",
            "1",
            &primary_ip.to_string(),
        ])
        .await;
        let primary_status = netbird_status_detail(primary).await?;
        let peer_status = netbird_status_detail(peer).await?;
        if status_has_connected_peer(&primary_status, peer_ip)
            && status_has_connected_peer(&peer_status, primary_ip)
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Err("NetBird peers did not report each other as Connected".into())
}

async fn netbird_volume(sidecar: &TunnelSidecar) -> Result<String, String> {
    let format =
        "{{range .Mounts}}{{if eq .Destination \"/var/lib/netbird\"}}{{.Name}}{{end}}{{end}}";
    let output = runtime_output(&["inspect", "--format", format, sidecar.container_name()]).await?;
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() && !name.is_empty() {
        Ok(name)
    } else {
        Err("NetBird state volume is missing".into())
    }
}

async fn assert_netbird_restart_identity(
    sidecar: &TunnelSidecar,
    runtime_dir: &Path,
) -> Result<String, String> {
    let name = sidecar.container_name();
    let first_id = tunnel_container_id(name)
        .await
        .ok_or("missing NetBird container ID")?;
    let first_ip = netbird_ipv4(name).await?;
    let first_volume = netbird_volume(sidecar).await?;
    sidecar.stop().await;
    std::fs::remove_file(runtime_dir.join(LABEL_SALT_FILE))
        .map_err(|error| format!("could not remove the runtime label salt: {error}"))?;
    sidecar
        .ensure_started()
        .await
        .map_err(|error| error.to_string())?;
    assert_ne!(
        first_id,
        tunnel_container_id(name).await.unwrap_or_default()
    );
    assert_eq!(first_ip, netbird_ipv4(name).await?);
    assert_eq!(first_volume, netbird_volume(sidecar).await?);
    Ok(first_volume)
}

async fn assert_netbird_reconnect(sidecar: &TunnelSidecar) -> Result<(), String> {
    let name = sidecar.container_name();
    let servers = std::env::var("LUNARWING_E2E_NETBIRD_SERVER_CONTAINER").unwrap_or_default();
    let mut restart = vec!["restart"];
    restart.extend(servers.split_whitespace());
    if restart.len() > 1 {
        runtime_success(&restart).await?;
    } else {
        runtime_success(&["exec", name, "netbird", "down"]).await?;
        runtime_success(&["exec", name, "netbird", "up"]).await?;
    }
    wait_netbird_ready(name).await?;
    sidecar
        .ensure_started()
        .await
        .map_err(|error| error.to_string())?;
    let mut stable_checks = 0;
    for _ in 0..60 {
        if sidecar.ensure_healthy().await.is_ok() {
            stable_checks += 1;
            if stable_checks == 3 {
                return Ok(());
            }
        } else {
            stable_checks = 0;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Err("NetBird did not remain ready after reconnect".into())
}

async fn assert_netbird_mark_rule(sidecar: &TunnelSidecar) -> Result<(), String> {
    let output = runtime_output(&[
        "exec",
        sidecar.container_name(),
        "nft",
        "list",
        "table",
        "inet",
        "lunarwing_sandbox_egress",
    ])
    .await?;
    if !output.status.success() {
        return Err("could not list the NetBird sidecar firewall".into());
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    let accepts = listing
        .lines()
        .map(str::trim)
        .filter(|line| {
            [
                "meta mark 0x0001bd00 accept",
                "mark 0x0001bd00 accept",
                "meta mark 0x1bd00 accept",
                "mark 0x1bd00 accept",
            ]
            .contains(line)
        })
        .count();
    assert_eq!(accepts, 1, "wrong NetBird mark rules:\n{listing}");
    assert!(listing.contains("oifname \"wt0\" accept"), "{listing}");
    Ok(())
}

async fn start_netbird_http_server(peer: &str) -> Result<(), String> {
    if runtime_success(&["exec", peer, "nc", "-z", "-w", "1", "127.0.0.1", "8080"])
        .await
        .is_ok()
    {
        return Ok(());
    }
    runtime_success(&[
        "exec",
        "-d",
        peer,
        "sh",
        "-c",
        // Content-Length lets the client complete without waiting for EOF, so
        // the listener can restart immediately (`-q` would leave a one-second
        // window with no listener and flake this probe).
        "while true; do printf 'HTTP/1.0 200 OK\\r\\nContent-Type: text/plain\\r\\nContent-Length: 21\\r\\n\\r\\nLUNARWING-NETBIRD-OK\\n' | nc -l -p 8080; done",
    ])
    .await?;
    for _ in 0..30 {
        if runtime_success(&["exec", peer, "nc", "-z", "-w", "1", "127.0.0.1", "8080"])
            .await
            .is_ok()
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err("the plain-peer HTTP listener never became ready".into())
}

async fn netbird_fqdn(container: &str) -> Result<String, String> {
    netbird_status_detail(container)
        .await?
        .lines()
        .find_map(|line| line.trim().strip_prefix("FQDN: "))
        .map(str::to_string)
        .ok_or_else(|| "NetBird status did not report an FQDN".into())
}

async fn assert_netbird_resolver_policy(sidecar: &TunnelSidecar) -> Result<String, String> {
    let name = sidecar.container_name();
    let resolver = netbird_ipv4(name).await?;
    let resolv_conf = sidecar_resolv_conf(sidecar).await?;
    let nameservers: Vec<&str> = resolv_conf
        .lines()
        .filter(|line| line.starts_with("nameserver "))
        .collect();
    let expected = format!("nameserver {resolver}");
    if nameservers.len() != 1 || nameservers[0] != expected {
        return Err(format!(
            "NetBird resolver file does not contain only its wt0 listener:\n{resolv_conf}"
        ));
    }
    let backup =
        runtime_output(&["exec", name, "cat", "/etc/resolv.conf.original.netbird"]).await?;
    if !backup.status.success() {
        return Err("NetBird's original resolver backup is missing".into());
    }
    let backup = String::from_utf8_lossy(&backup.stdout).into_owned();
    let listing = runtime_output(&[
        "exec",
        name,
        "nft",
        "list",
        "table",
        "inet",
        "lunarwing_sandbox_egress",
    ])
    .await?;
    if !listing.status.success() {
        return Err("could not list the NetBird DNS firewall rules".into());
    }
    let listing = String::from_utf8_lossy(&listing.stdout);
    for protocol in ["udp", "tcp"] {
        let expected = format!("ip daddr {resolver} {protocol} dport 53 accept");
        if !listing.contains(&expected) {
            return Err(format!("missing {expected:?} in:\n{listing}"));
        }
    }
    for original in backup
        .lines()
        .filter_map(|line| line.strip_prefix("nameserver "))
    {
        let original = original.trim();
        if resolv_conf.contains(&format!("nameserver {original}\n"))
            || listing.contains(&format!("daddr {original} "))
        {
            return Err(format!("former resolver {original} remains available"));
        }
    }
    Ok(backup)
}

fn valid_probe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '-')
}

fn netbird_dns_probe(peer_fqdn: &str, peer_ip: IpAddr) -> Result<String, String> {
    if !valid_probe_name(peer_fqdn) {
        return Err("unsafe NetBird peer name".into());
    }
    let mut probe = format!(
        "nslookup -type=A {peer_fqdn} 2>&1 | grep -q 'Address: {peer_ip}' \
         && echo LUNARWING-NETBIRD-PEER-DNS-OK; "
    );
    if let Ok(name) = std::env::var("LUNARWING_E2E_NETBIRD_DNS_NAME") {
        let expected = required_env("LUNARWING_E2E_NETBIRD_DNS_ADDRESS")?
            .parse::<IpAddr>()
            .map_err(|_| "invalid NetBird DNS test address".to_string())?;
        if !valid_probe_name(&name) {
            return Err("unsafe NetBird DNS test name".into());
        }
        probe.push_str(&format!(
            "nslookup -type=A {name} 2>&1 | grep -q 'Address: {expected}' \
             && echo LUNARWING-NETBIRD-ZONE-DNS-OK; "
        ));
    }
    if let Ok(expected) = std::env::var("LUNARWING_E2E_NETBIRD_PUBLIC_ADDRESS") {
        let expected = expected
            .parse::<IpAddr>()
            .map_err(|_| "invalid NetBird public DNS test address".to_string())?;
        probe.push_str(&format!(
            "nslookup -type=A example.com 2>&1 | grep -q 'Address: {expected}' \
             && echo LUNARWING-NETBIRD-PUBLIC-DNS-OK; "
        ));
    } else {
        // WI#724 ADN-1: without a nameserver group that answers public names,
        // a lookup for one asked of the listener must not resolve. NetBird
        // registers the backup file's nameservers as its last-resort upstream,
        // so this is the one path where the old uplink DNS channel could
        // survive; the caller pairs the marker's absence with a capture check.
        // The answer line is the only `Address:` without a `#53` port suffix,
        // so the server header cannot satisfy this match.
        probe.push_str(
            "nslookup -type=A example.com 2>&1 \
             | grep -Eq '^Address:[[:space:]]*[0-9]+\\.[0-9]+\\.[0-9]+\\.[0-9]+$' \
             && echo LUNARWING-NETBIRD-PUBLIC-DNS-LEAK; ",
        );
    }
    Ok(probe)
}

async fn start_netbird_dns_fixture(peer: &str) -> Result<(), String> {
    let Ok(name) = std::env::var("LUNARWING_E2E_NETBIRD_DNS_NAME") else {
        return Ok(());
    };
    if !valid_probe_name(&name) {
        return Err("unsafe NetBird DNS test name".into());
    }
    let expected = required_env("LUNARWING_E2E_NETBIRD_DNS_ADDRESS")?
        .parse::<IpAddr>()
        .map_err(|_| "invalid NetBird DNS test address".to_string())?;
    let peer_ip = netbird_ipv4(peer).await?;
    runtime_success(&["exec", peer, "netbird", "down"]).await?;
    runtime_success(&[
        "exec",
        peer,
        "netbird",
        "up",
        "--disable-dns",
        "--dns-resolver-address",
        "127.0.0.1:5053",
    ])
    .await?;
    wait_netbird_ready(peer).await?;
    let mut args = vec![
        "exec".to_string(),
        "-d".to_string(),
        peer.to_string(),
        "dnsmasq".to_string(),
        "--no-daemon".to_string(),
        "--bind-interfaces".to_string(),
        format!("--listen-address={peer_ip}"),
        "--no-resolv".to_string(),
        format!("--address=/{name}/{expected}"),
    ];
    if let Ok(public) = std::env::var("LUNARWING_E2E_NETBIRD_PUBLIC_ADDRESS") {
        let public = public
            .parse::<IpAddr>()
            .map_err(|_| "invalid NetBird public DNS test address".to_string())?;
        args.push(format!("--address=/example.com/{public}"));
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    runtime_success(&refs).await?;
    let peer_ip = peer_ip.to_string();
    let expected = expected.to_string();
    for _ in 0..30 {
        if let Ok(output) =
            runtime_output(&["exec", peer, "nslookup", "-type=a", &name, &peer_ip]).await
            && output.status.success()
            && String::from_utf8_lossy(&output.stdout).contains(&expected)
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err("the in-overlay NetBird DNS fixture did not become ready".into())
}

async fn assert_netbird_joined_run(
    sidecar: &TunnelSidecar,
    image: &str,
    workdir: &Path,
    peer: &str,
) -> Result<(), String> {
    let peer_ip = netbird_ipv4(peer).await?;
    let peer_fqdn = netbird_fqdn(peer).await?;
    let dns_probe = netbird_dns_probe(&peer_fqdn, peer_ip)?;
    start_netbird_http_server(peer).await?;
    let container_id = sidecar
        .ensure_healthy()
        .await
        .map_err(|error| error.to_string())?;
    let backup = assert_netbird_resolver_policy(sidecar).await?;
    let old_resolver_probe = old_resolver_probe(&backup);
    let resolv_conf = sidecar
        .tunnel_resolv_conf()
        .map_err(|error| error.to_string())?
        .ok_or("NetBird resolver file is not staged for joined runs")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&resolv_conf)
            .map_err(|error| error.to_string())?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644, "joined resolver file is not readable");
    }
    let runner = CliRunner::detect(tunnel_sandbox_runtime(), image.to_string())
        .await
        .map_err(|error| error.to_string())?;
    let limits = ResourceLimits {
        timeout: Duration::from_secs(120),
        ..ResourceLimits::default()
    };
    let command = format!(
        "cat /etc/resolv.conf; cat /proc/net/dev; cat /proc/self/mountinfo; \
         wget -qO- -t 1 -T 5 http://{peer_ip}:8080/ | grep -q LUNARWING-NETBIRD-OK \
         && echo LUNARWING-NETBIRD-OVERLAY-OK; \
         {dns_probe} {old_resolver_probe} \
         wget -qO- -t 1 -T 4 http://1.1.1.1/ >/dev/null 2>&1 \
         && echo LUNARWING-NETBIRD-UPLINK-OPEN; \
         wget -qO- -t 1 -T 3 http://169.254.169.254/ >/dev/null 2>&1 \
         && echo LUNARWING-NETBIRD-METADATA-OPEN; true"
    );
    let output = runner
        .execute(ExecParams {
            command: &command,
            working_dir: workdir,
            policy: SandboxPolicy::ReadOnly,
            limits: &limits,
            env: &HashMap::new(),
            network: SandboxNetworkMode::Tunnel,
            proxy_port: 0,
            tunnel: Some(TunnelRunConfig {
                container_id: &container_id,
                dns: &[],
                resolv_conf: Some(resolv_conf.as_path()),
            }),
            protected_paths: &[],
            tenant_logs: false,
        })
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(output.exit_code, 0, "{}{}", output.stdout, output.stderr);
    assert_read_only_resolver_mount(&output.stdout);
    assert!(output.stdout.contains("wt0"), "joined run has no wt0");
    for marker in [
        "LUNARWING-NETBIRD-OVERLAY-OK",
        "LUNARWING-NETBIRD-PEER-DNS-OK",
    ] {
        assert!(
            output.stdout.contains(marker),
            "missing {marker}: {}{}",
            output.stdout,
            output.stderr
        );
    }
    if std::env::var("LUNARWING_E2E_NETBIRD_DNS_NAME").is_ok() {
        assert!(output.stdout.contains("LUNARWING-NETBIRD-ZONE-DNS-OK"));
    }
    if std::env::var("LUNARWING_E2E_NETBIRD_PUBLIC_ADDRESS").is_ok() {
        assert!(output.stdout.contains("LUNARWING-NETBIRD-PUBLIC-DNS-OK"));
    } else {
        // WI#724 ADN-1: no nameserver group answers public names, so asking
        // the listener for one must not resolve. The host-side port-53 capture
        // for this run must also stay at zero (see the guide's bump checklist).
        assert!(
            !output.stdout.contains("LUNARWING-NETBIRD-PUBLIC-DNS-LEAK"),
            "a public name resolved without a nameserver group: {}{}",
            output.stdout,
            output.stderr
        );
    }
    assert!(!output.stdout.contains("LUNARWING-NETBIRD-UPLINK-OPEN"));
    assert!(!output.stdout.contains("LUNARWING-NETBIRD-METADATA-OPEN"));
    assert!(!output.stdout.contains("LUNARWING-OLD-RESOLVER-OPEN"));
    Ok(())
}

async fn wait_local_listener(sidecar: &TunnelSidecar) -> Result<(), String> {
    for _ in 0..30 {
        if runtime_success(&[
            "exec",
            sidecar.container_name(),
            "nc",
            "-z",
            "-w",
            "1",
            "127.0.0.1",
            "18080",
        ])
        .await
        .is_ok()
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err("the sandbox listener never became ready".into())
}

async fn assert_netbird_ingress_denied(primary: &TunnelSidecar, peer: &str) -> Result<(), String> {
    assert_netbird_peers_connected(primary.container_name(), peer).await?;
    let primary_ip = netbird_ipv4(primary.container_name()).await?;
    runtime_success(&[
        "exec",
        "-d",
        primary.container_name(),
        "sh",
        "-c",
        "while true; do nc -l -p 18080; done",
    ])
    .await?;
    wait_local_listener(primary).await?;
    let output = runtime_output(&[
        "exec",
        peer,
        "nc",
        "-z",
        "-w",
        "3",
        &primary_ip.to_string(),
        "18080",
    ])
    .await?;
    if output.status.success() {
        return Err("peer-initiated connection reached the sandbox listener".into());
    }
    wait_local_listener(primary).await?;
    Ok(())
}

async fn cleanup_netbird_fixtures(peer: &str, volume_prefix: &str) -> Result<(), String> {
    // The peer and its volume may never have been created if startup failed.
    let removed = runtime_success(&["rm", "-f", peer]).await;
    let peer_check = runtime_names(&["ps", "-a", "--format", "{{.Names}}"])
        .await
        .and_then(|names| {
            if names.iter().any(|name| name == peer) {
                removed?;
                Err(format!("NetBird test peer {peer} remains"))
            } else {
                Ok(())
            }
        });
    let mut errors: Vec<_> = peer_check.err().into_iter().collect();
    match runtime_names(&["volume", "ls", "--format", "{{.Name}}"]).await {
        Ok(names) => {
            for name in names
                .iter()
                .filter(|name| *name == peer || name.starts_with(volume_prefix))
            {
                if let Err(error) = runtime_success(&["volume", "rm", name]).await {
                    errors.push(format!("remove NetBird test volume {name}: {error}"));
                }
            }
        }
        Err(error) => errors.push(format!("list NetBird test volumes: {error}")),
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

#[tokio::test]
async fn tunnel_sidecar_netbird_live() {
    if !tunnel_lane_open() || !gate_open("LUNARWING_E2E_NETBIRD_TESTS") {
        eprintln!(
            "skipping: set the tunnel lane gates (LUNARWING_E2E_TUNNEL_TESTS=1 and one \
             runtime gate) plus LUNARWING_E2E_NETBIRD_TESTS=1"
        );
        return;
    }
    let check_units = detached_unit_preflight()
        .await
        .expect("detached-unit prerequisites");
    let image = required_env("LUNARWING_E2E_NETBIRD_IMAGE").expect("NetBird live image");
    let management_url =
        required_env("LUNARWING_E2E_NETBIRD_MANAGEMENT_URL").expect("NetBird live management URL");
    let setup_key = required_netbird_setup_key().expect("NetBird live setup key");
    let mlkem = mlkem_mode_from_env();
    eprintln!(
        "LUNARWING-NETBIRD-MLKEM-MODE enabled={} strict={}",
        mlkem.enabled, mlkem.strict
    );
    let baseline = leftover_baseline()
        .await
        .expect("tunnel container baseline");
    let scratch = tempfile::Builder::new()
        .prefix("lw-netbird-live-")
        .tempdir()
        .expect("workdir");
    let workdir = scratch.path();
    let primary_dir = workdir.join("primary");
    std::fs::create_dir_all(&primary_dir).expect("primary instance dir");
    let runtime_dir = private_runtime_dir(workdir);
    let primary = TunnelSidecar::for_instance_with_runtime_dir(
        tunnel_runtime(),
        TunnelSidecarConfig {
            provider: TunnelProvider::Netbird,
            image: Some(image.clone()),
            netbird_management_url: Some(management_url.clone()),
            netbird_setup_key: Some(SecretString::from(setup_key.clone())),
            netbird_pq_mlkem: mlkem.enabled,
            netbird_pq_mlkem_strict: mlkem.strict,
            startup_timeout: Duration::from_secs(120),
            ..TunnelSidecarConfig::default()
        },
        &primary_dir,
        &runtime_dir,
    );
    let peer_name = format!("{}-plain-peer", primary.container_name());
    let volume_prefix = format!("{}-netbird-", primary.container_name());
    let units = if check_units {
        vec![primary.container_name()]
    } else {
        vec![]
    };
    let exercise = async {
        // Measured for WI#604 ZT-1: NetBird start time against the 20-second
        // per-run provider cap.
        let fresh_start = std::time::Instant::now();
        primary
            .ensure_started()
            .await
            .map_err(|error| error.to_string())?;
        eprintln!(
            "LUNARWING-NETBIRD-FRESH-START-SECONDS={:.2}",
            fresh_start.elapsed().as_secs_f64()
        );
        let peer_env = write_peer_env_file(workdir, &management_url, &setup_key, &mlkem)?;
        start_plain_netbird_peer(&image, &peer_name, &peer_env).await?;
        start_netbird_dns_fixture(&peer_name).await?;
        assert_netbird_peers_connected(primary.container_name(), &peer_name).await?;
        if let Ok(peer_ip) = netbird_ipv4(&peer_name).await {
            report_peer_quantum_resistance(primary.container_name(), &peer_name, peer_ip).await;
        } else {
            eprintln!("LUNARWING-NETBIRD-PEER-QUANTUM sidecar_view=unknown peer_view=unknown");
        }
        if check_units {
            check_detached_helper_used(primary.container_name()).await?;
        }
        assert_netbird_mark_rule(&primary).await?;
        assert_netbird_joined_run(&primary, &image, workdir, &peer_name).await?;
        let primary_volume = netbird_volume(&primary).await?;
        assert_eq!(
            primary_volume,
            assert_netbird_restart_identity(&primary, &runtime_dir).await?
        );
        assert_netbird_reconnect(&primary).await?;
        assert_netbird_joined_run(&primary, &image, workdir, &peer_name).await?;
        assert_netbird_ingress_denied(&primary, &peer_name).await?;
        // WI#604 ZT-1: the per-run recovery path (sidecar-owned attempt plus
        // the single lifecycle lock) must replace a killed sidecar in time.
        let killed = runtime_success(&["kill", primary.container_name()]).await;
        let recovery = std::time::Instant::now();
        let recovered = primary.container_for_run().await;
        eprintln!(
            "LUNARWING-NETBIRD-RUN-RECOVERY-SECONDS={:.2} ok={} kill_ok={}",
            recovery.elapsed().as_secs_f64(),
            recovered.is_ok(),
            killed.is_ok()
        );
        // A failed kill leaves the original sidecar healthy, so a healthy
        // lookup then proves nothing about replacement. Credit recovery only
        // when the kill succeeded and the replacement came back.
        recovery_replacement_outcome(killed, recovered.map_err(|error| error.to_string()))
    };
    with_lane_cleanup(exercise, async {
        primary.stop().await;
        let peer = cleanup_netbird_fixtures(&peer_name, &volume_prefix).await;
        let teardown = verify_lane_teardown("the NetBird live lane", &baseline, &units).await;
        match (peer, teardown) {
            (Err(peer), Err(teardown)) => Err(format!("{peer}\n{teardown}")),
            (peer, teardown) => peer.and(teardown),
        }
    })
    .await
    .expect("live NetBird connectivity, joined-run, reconnect, identity, and ingress checks");
}
