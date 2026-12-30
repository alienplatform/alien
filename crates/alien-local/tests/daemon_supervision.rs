//! Integration tests for runtime-less local Daemon supervision.
//!
//! These prove local Daemon supervision *without* needing Docker or a real
//! OCI build: the app binary is spawned as a DIRECT child of the supervisor (no runtime
//! wrapper), the supervisor captures the app's output, and the child's environment is the
//! resolved one — plain bindings and receiver config present, the vault-load marker
//! (`ALIEN_SECRETS`) and worker-runtime signals (`ALIEN_TRANSPORT`,
//! `ALIEN_WORKER_GRPC_ADDRESS`, `ALIEN_BINDINGS_GRPC_ADDRESS`) absent.
//!
//! The "app" is a tiny `/bin/sh` script that dumps its parent pid and environment to a file,
//! then blocks so the supervisor sees a long-running process. This is a faithful stand-in for
//! the real app process: the manager launches it exactly as it launches a compiled entrypoint.
//!
//! Unix-only: the harness relies on `$PPID` and a POSIX shell.
#![cfg(unix)]

use alien_local::LocalBindingsProvider;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

/// Seeds a daemon "extracted image" directory with a shell-script entrypoint and the metadata the
/// manager reads at start. The script records its parent pid and full environment to `out_file`,
/// then sleeps so the supervisor observes a running process.
fn seed_script_daemon(state_dir: &Path, daemon_id: &str, out_file: &Path) -> PathBuf {
    let daemon_dir = state_dir.join("daemons").join(daemon_id);
    std::fs::create_dir_all(&daemon_dir).unwrap();

    let script_path = daemon_dir.join("run.sh");
    let script = format!(
        "#!/bin/sh\n\
         {{\n\
           echo \"PPID=$PPID\"\n\
           env\n\
         }} > '{out}'\n\
         sleep 60\n",
        out = out_file.display()
    );
    std::fs::write(&script_path, script).unwrap();

    // WorkerMetadata is (de)serialized with its Rust field names (no rename). Only the entrypoint
    // command and paths matter here; env/port are set live at start_daemon.
    let metadata = serde_json::json!({
        "worker_id": daemon_id,
        "extracted_path": daemon_dir.to_str().unwrap(),
        "env_vars": {},
        "runtime_command": ["/bin/sh", script_path.to_str().unwrap()],
        "working_dir": null,
        "transport_port": null,
        "runtime_only_binding_names": [],
    });
    std::fs::write(
        daemon_dir.join("metadata.json"),
        serde_json::to_string_pretty(&metadata).unwrap(),
    )
    .unwrap();

    script_path
}

/// Waits until `path` exists and is non-empty, then returns its contents.
async fn read_when_ready(path: &Path, timeout: Duration) -> String {
    let start = std::time::Instant::now();
    loop {
        if let Ok(contents) = std::fs::read_to_string(path) {
            if !contents.is_empty() {
                return contents;
            }
        }
        if start.elapsed() > timeout {
            panic!("daemon output file never appeared at {}", path.display());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Gives the manager's spawned monitor task time to run its one-time startup recovery scan (over
/// still-empty state) and park on its polling interval, so it won't later re-adopt a daemon from
/// preserved metadata mid-test. The scan over empty/absent dirs is near-instant once scheduled.
async fn settle_initial_recovery() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

fn parse_env(dump: &str) -> HashMap<String, String> {
    dump.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The daemon app runs as a direct child of the supervisor and its environment is the resolved
/// one — receiver config and bindings present, the vault-load marker and worker-runtime transport
/// signals absent. This test covers the Daemon guarantees that can be proven
/// without Docker: process-tree parentage and the local Daemon env audit.
#[tokio::test]
async fn daemon_runs_as_direct_child_with_resolved_env() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();

    // Create the provider (and its recovery monitor) BEFORE seeding metadata, mirroring the real
    // flow where extraction writes metadata after the manager exists. Seeding first would let the
    // one-time startup recovery scan auto-start the daemon out from under the test.
    let provider = LocalBindingsProvider::new(&state_dir).unwrap();
    let manager = provider.worker_manager();
    // Let the monitor's initial (empty) recovery scan complete before any metadata exists, so it
    // can't later re-adopt this daemon from the metadata `stop` intentionally preserves.
    settle_initial_recovery().await;

    let out_file = temp.path().join("daemon-env.txt");
    seed_script_daemon(&state_dir, "gateway", &out_file);

    // The controller resolves bindings + receiver config + secrets into plain env vars. We pass a
    // representative set, including an `ALIEN_SECRETS` marker the supervisor must strip.
    let mut env_vars = HashMap::new();
    env_vars.insert(
        "ALIEN_DATA_BINDING".to_string(),
        r#"{"service":"local","path":"/mnt/storage/data"}"#.to_string(),
    );
    env_vars.insert(
        "ALIEN_COMMANDS_URL".to_string(),
        "http://localhost:9999/v1".to_string(),
    );
    env_vars.insert("ALIEN_DEPLOYMENT_ID".to_string(), "dep-1".to_string());
    env_vars.insert("MY_SECRET".to_string(), "s3cr3t-value".to_string());
    // Markers that must never reach the app on the local platform:
    env_vars.insert("ALIEN_SECRETS".to_string(), "vault://ignored".to_string());
    env_vars.insert(
        "ALIEN_RUNTIME_SECRETS".to_string(),
        "vault://ignored-runtime".to_string(),
    );
    env_vars.insert(
        "OTEL_EXPORTER_OTLP_HEADERS".to_string(),
        "authorization=Bearer direct-token".to_string(),
    );

    manager
        .start_daemon(
            "gateway",
            env_vars,
            alien_local::DaemonLaunchOptions {
                // The resolved secret's NAME is runtime-only: the value must
                // reach the process env but never the persisted metadata.
                runtime_only_env_names: vec![
                    "MY_SECRET".to_string(),
                    "OTEL_EXPORTER_OTLP_HEADERS".to_string(),
                ],
                ..Default::default()
            },
        )
        .await
        .expect("daemon should start under direct supervision");

    assert!(manager.is_daemon_running("gateway").await);

    let child_pid = manager
        .daemon_pid("gateway")
        .await
        .expect("supervisor must know the app process pid");

    let dump = read_when_ready(&out_file, Duration::from_secs(10)).await;
    let env = parse_env(&dump);

    // Process tree: the app's parent is THIS supervisor process, i.e. the app is a direct child
    // with no wrapper process in between.
    let reported_ppid: u32 = dump
        .lines()
        .find_map(|line| line.strip_prefix("PPID="))
        .and_then(|value| value.trim().parse().ok())
        .expect("script should report its parent pid");
    assert_eq!(
        reported_ppid,
        std::process::id(),
        "daemon app must be a direct child of the supervisor process"
    );
    assert!(child_pid > 0, "supervisor should track a real pid");

    // Env audit: no vault-load marker, no worker-runtime transport/gRPC signals.
    for forbidden in [
        "ALIEN_SECRETS",
        "ALIEN_RUNTIME_SECRETS",
        "ALIEN_TRANSPORT",
        "ALIEN_WORKER_GRPC_ADDRESS",
        "ALIEN_BINDINGS_GRPC_ADDRESS",
    ] {
        assert!(
            !env.contains_key(forbidden),
            "local Daemon env must not contain {forbidden}; got keys: {:?}",
            env.keys().collect::<Vec<_>>()
        );
    }

    // Resolved values the app is meant to see are present and plain.
    assert_eq!(
        env.get("ALIEN_DATA_BINDING").map(String::as_str),
        Some(r#"{"service":"local","path":"/mnt/storage/data"}"#)
    );
    assert_eq!(
        env.get("ALIEN_COMMANDS_URL").map(String::as_str),
        Some("http://localhost:9999/v1"),
        "command receiver config must flow to a local Daemon"
    );
    assert_eq!(
        env.get("MY_SECRET").map(String::as_str),
        Some("s3cr3t-value"),
        "resolved secret must reach the app as a plain env var"
    );
    assert_eq!(
        env.get("OTEL_EXPORTER_OTLP_HEADERS").map(String::as_str),
        Some("authorization=Bearer direct-token"),
        "runtime-less local Daemon must receive direct monitoring auth"
    );

    // The persisted metadata must NOT contain the secret value ("password
    // never persisted" invariant): a crash restart uses the in-memory live
    // env; cold recovery defers to the controller for fresh resolution.
    let persisted = std::fs::read_to_string(
        state_dir
            .join("daemons")
            .join("gateway")
            .join("metadata.json"),
    )
    .expect("daemon metadata must exist");
    assert!(
        !persisted.contains("s3cr3t-value"),
        "resolved secret value must never persist to metadata.json: {persisted}"
    );
    assert!(
        !persisted.contains("direct-token"),
        "monitoring credential must never persist to metadata.json: {persisted}"
    );
    assert!(
        persisted.contains("MY_SECRET"),
        "the secret's NAME must persist (runtime_only_env_names) so restarts know the shape"
    );
    assert!(persisted.contains("OTEL_EXPORTER_OTLP_HEADERS"));

    manager
        .stop_daemon("gateway")
        .await
        .expect("daemon should stop");
    assert!(!manager.is_daemon_running("gateway").await);
}

/// Stopping a daemon delivers SIGTERM first and gives the app its drain window: a daemon that
/// traps SIGTERM gets to run its handler (proven by the marker file it writes) before the
/// supervisor would escalate to SIGKILL. Guards the graceful half of the shutdown path — an
/// immediate-kill regression makes the trap never fire and the marker never appear.
#[tokio::test]
async fn stopping_daemon_delivers_sigterm_and_honors_the_drain_window() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();

    let provider = LocalBindingsProvider::new(&state_dir).unwrap();
    let manager = provider.worker_manager();
    settle_initial_recovery().await;

    // A daemon that traps SIGTERM, writes a drain marker, then exits cleanly.
    let daemon_dir = state_dir.join("daemons").join("drainer");
    std::fs::create_dir_all(&daemon_dir).unwrap();
    let ready_file = temp.path().join("drainer-ready.txt");
    let drain_file = temp.path().join("drainer-drained.txt");
    let script_path = daemon_dir.join("run.sh");
    std::fs::write(
        &script_path,
        format!(
            "#!/bin/sh\n\
             trap 'echo drained > \"{drain}\"; exit 0' TERM\n\
             echo ready > \"{ready}\"\n\
             while :; do sleep 0.1; done\n",
            drain = drain_file.display(),
            ready = ready_file.display()
        ),
    )
    .unwrap();
    std::fs::write(
        daemon_dir.join("metadata.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "worker_id": "drainer",
            "extracted_path": daemon_dir.to_str().unwrap(),
            "env_vars": {},
            "runtime_command": ["/bin/sh", script_path.to_str().unwrap()],
            "working_dir": null,
            "transport_port": null,
            "runtime_only_binding_names": [],
        }))
        .unwrap(),
    )
    .unwrap();

    manager
        .start_daemon(
            "drainer",
            HashMap::new(),
            alien_local::DaemonLaunchOptions {
                stop_grace_period_seconds: Some(10),
                ..Default::default()
            },
        )
        .await
        .expect("daemon should start");
    read_when_ready(&ready_file, Duration::from_secs(10)).await;

    manager.stop_daemon("drainer").await.expect("stop daemon");

    // The trap handler must have run: SIGTERM was delivered and the process
    // was given time to drain instead of being SIGKILLed outright.
    let marker = read_when_ready(&drain_file, Duration::from_secs(5)).await;
    assert_eq!(marker.trim(), "drained");
    assert!(!manager.is_daemon_running("drainer").await);
}

/// Stopping a daemon terminates its app process; a subsequent health check fails. Guards the
/// supervisor's shutdown path (kill child on shutdown signal) end to end.
#[tokio::test]
async fn stopping_daemon_kills_the_app_process() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();

    let provider = LocalBindingsProvider::new(&state_dir).unwrap();
    let manager = provider.worker_manager();
    settle_initial_recovery().await;

    let out_file = temp.path().join("stop-env.txt");
    seed_script_daemon(&state_dir, "worker-d", &out_file);

    manager
        .start_daemon("worker-d", HashMap::new(), Default::default())
        .await
        .expect("daemon should start");

    // Confirm it actually reached "running app" before we stop it.
    read_when_ready(&out_file, Duration::from_secs(10)).await;
    manager
        .check_daemon_health("worker-d")
        .await
        .expect("running daemon should be healthy");

    manager.stop_daemon("worker-d").await.expect("stop daemon");

    assert!(!manager.is_daemon_running("worker-d").await);
    assert!(
        manager.check_daemon_health("worker-d").await.is_err(),
        "health check must fail once the daemon is stopped"
    );
}

/// Exercises the real supervisor and owned OTLP exporter with an external producer.
/// Run explicitly in an isolated environment, then assert the stored records at the receiver.
#[tokio::test]
#[ignore = "requires producer command, OTLP endpoint, and delivery receipt path"]
async fn exports_external_producer_through_daemon_supervision() {
    let command: Vec<String> = serde_json::from_str(
        &std::env::var("LOGNORM_TEST_PRODUCER_COMMAND").expect("producer command JSON"),
    )
    .expect("command array");
    let endpoint = std::env::var("LOGNORM_TEST_OTLP_ENDPOINT").expect("OTLP endpoint");
    let receipt = PathBuf::from(
        std::env::var("LOGNORM_TEST_DELIVERY_RECEIPT").expect("delivery receipt path"),
    );
    assert!(!receipt.exists(), "receipt must be unique to this run");
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let provider = LocalBindingsProvider::new(&state_dir).unwrap();
    let manager = provider.worker_manager();
    let daemon_dir = state_dir.join("daemons").join("example");
    std::fs::create_dir_all(&daemon_dir).unwrap();
    let metadata = serde_json::json!({
        "worker_id": "example", "extracted_path": daemon_dir,
        "env_vars": {}, "runtime_command": command,
        "working_dir": null, "transport_port": null,
        "runtime_only_binding_names": []
    });
    std::fs::write(
        daemon_dir.join("metadata.json"),
        serde_json::to_vec(&metadata).unwrap(),
    )
    .unwrap();
    let env_vars = HashMap::from([
        ("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT".to_owned(), endpoint),
        (
            "OTEL_SERVICE_NAME".to_owned(),
            "lognorm-daemon-validation".to_owned(),
        ),
    ]);
    manager
        .start_daemon("example", env_vars, Default::default())
        .await
        .unwrap();
    assert!(manager.is_daemon_running("example").await);
    // The external receiver writes this only after acknowledging this run.
    read_when_ready(&receipt, Duration::from_secs(30)).await;
    manager.stop_daemon("example").await.unwrap();
    assert!(!manager.is_daemon_running("example").await);
}

/// Seeds a daemon whose entrypoint is `/bin/sh -c <body>`.
fn seed_shell_daemon(state_dir: &Path, daemon_id: &str, body: &str) {
    let daemon_dir = state_dir.join("daemons").join(daemon_id);
    std::fs::create_dir_all(&daemon_dir).unwrap();
    let metadata = serde_json::json!({
        "worker_id": daemon_id,
        "extracted_path": daemon_dir.to_str().unwrap(),
        "env_vars": {},
        "runtime_command": ["/bin/sh", "-c", body],
        "working_dir": null,
        "transport_port": null,
        "runtime_only_binding_names": [],
    });
    std::fs::write(
        daemon_dir.join("metadata.json"),
        serde_json::to_string_pretty(&metadata).unwrap(),
    )
    .unwrap();
}

/// A process that dies right after launch is not "started": the start fails with its exit code
/// and the last stderr lines, instead of reporting success and looping silently afterwards.
#[tokio::test]
async fn a_daemon_that_dies_at_startup_fails_the_start_with_its_stderr() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let provider = LocalBindingsProvider::new(&state_dir).unwrap();
    let manager = provider.worker_manager();
    settle_initial_recovery().await;

    seed_shell_daemon(
        &state_dir,
        "crasher",
        "echo 'missing CONFIG_URL' >&2; exit 3",
    );

    let error = manager
        .start_daemon("crasher", HashMap::new(), Default::default())
        .await
        .expect_err("a daemon that exits during startup must fail the start");
    let text = format!("{error:?}");
    assert!(text.contains("exited with code 3"), "{text}");
    assert!(text.contains("missing CONFIG_URL"), "{text}");
    assert!(!manager.is_daemon_running("crasher").await);
}

/// A daemon that ran past startup and then died leaves its exit (code, run time, stderr tail)
/// for its controller, once, so the controller can count quick exits and name the cause.
#[tokio::test]
async fn a_crashed_daemon_leaves_its_exit_for_the_controller() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let provider = LocalBindingsProvider::new(&state_dir).unwrap();
    let manager = provider.worker_manager();
    settle_initial_recovery().await;

    seed_shell_daemon(
        &state_dir,
        "late-crasher",
        "sleep 2; echo 'lost the database' >&2; exit 7",
    );
    manager
        .start_daemon("late-crasher", HashMap::new(), Default::default())
        .await
        .expect("a daemon alive after the startup check has started");
    assert!(manager.is_daemon_running("late-crasher").await);

    // The reaper runs every 5 seconds.
    let mut exit = None;
    for _ in 0..40 {
        exit = manager.take_daemon_exit("late-crasher").await;
        if exit.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let exit = exit.expect("the reaper records how the daemon ended");
    assert!(
        exit.reason.contains("exited with code 7"),
        "{}",
        exit.reason
    );
    assert_eq!(exit.stderr_tail, vec!["lost the database".to_string()]);
    assert!(exit.ran_for < Duration::from_secs(30));
    assert!(!manager.is_daemon_running("late-crasher").await);
    // Read once.
    assert!(manager.take_daemon_exit("late-crasher").await.is_none());
}
