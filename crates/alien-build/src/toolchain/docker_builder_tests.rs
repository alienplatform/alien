//! Exercise builder selection in subprocesses so PATH/daemon settings cannot leak between tests.
use super::DockerToolchain;
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command};
use tempfile::TempDir;

struct DockerFixture {
    directory: TempDir,
}

impl DockerFixture {
    fn new(scenario: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("docker");
        fs::write(&executable, include_str!("testdata/docker-builder.py")).unwrap();
        fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
        let builders = if scenario.starts_with("provider") {
            vec!["provider-owned"]
        } else {
            vec![]
        };
        fs::write(
            directory.path().join("state.json"),
            serde_json::to_vec(&json!({
                "scenario": scenario,
                "builders": builders,
                "calls": [],
                "creates": [],
                "initialMisses": 0,
                "bootstraps": 0,
                "activeBootstraps": 0,
                "maxConcurrentBootstraps": 0
            }))
            .unwrap(),
        )
        .unwrap();
        Self { directory }
    }

    fn select(&self) -> Child {
        self.spawn_test(
            "toolchain::docker::builder_tests::selection_subprocess",
            &self.directory.path().join("cache"),
        )
    }

    fn select_with_cache(&self, name: &str) -> Child {
        self.spawn_test(
            "toolchain::docker::builder_tests::selection_subprocess",
            &self.directory.path().join(name),
        )
    }

    fn select_concurrent_in_process(&self) -> Child {
        self.spawn_test(
            "toolchain::docker::builder_tests::concurrent_selection_subprocess",
            &self.directory.path().join("cache"),
        )
    }

    fn spawn_test(&self, test_name: &str, cache_dir: &std::path::Path) -> Child {
        let mut paths = vec![self.directory.path().to_path_buf()];
        paths.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
        let home_dir = cache_dir.join("home");
        let xdg_cache_dir = cache_dir.join("xdg");
        fs::create_dir_all(&home_dir).unwrap();
        fs::create_dir_all(&xdg_cache_dir).unwrap();
        Command::new(env::current_exe().unwrap())
            .args(["--exact", test_name, "--ignored", "--nocapture"])
            .env("PATH", env::join_paths(paths).unwrap())
            .env("HOME", &home_dir)
            .env("XDG_CACHE_HOME", &xdg_cache_dir)
            .env("ALIEN_BUILDER_SELECTION_TEST", "1")
            .env("DOCKER_HOST", "unix:///invalid-ambient-host.sock")
            .env("DOCKER_CONTEXT", "ambient-context")
            .env_remove("BUILDX_BUILDER")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.directory.path().join("state.json")).unwrap())
            .unwrap()
    }
}

fn selected(child: Child) -> String {
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "selection failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("SELECTED_BUILDER="))
        .expect("subprocess must report its selected builder")
        .to_owned()
}

#[tokio::test]
#[ignore = "Subprocess entry point invoked by the builder lifecycle tests"]
async fn selection_subprocess() {
    assert_eq!(env::var("ALIEN_BUILDER_SELECTION_TEST").unwrap(), "1");
    let builder = DockerToolchain::select_builder().await.unwrap();
    println!("SELECTED_BUILDER={}", builder.name);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 5)]
#[ignore = "Subprocess entry point invoked by the builder lifecycle tests"]
async fn concurrent_selection_subprocess() {
    assert_eq!(env::var("ALIEN_BUILDER_SELECTION_TEST").unwrap(), "1");
    let mut handles = Vec::new();
    for _ in 0..5 {
        handles.push(tokio::spawn(DockerToolchain::select_builder()));
    }
    let mut names = Vec::new();
    for handle in handles {
        let builder = handle.await.unwrap().unwrap();
        names.push(builder.name);
    }
    let first = &names[0];
    for name in &names[1..] {
        assert_eq!(name, first);
    }
    println!("SELECTED_BUILDER={first}");
}

#[test]
fn concurrent_first_users_share_the_created_builder() {
    let fixture = DockerFixture::new("concurrent");
    // Distinct cache directories model separate hosts sharing one remote Docker daemon.
    let first = fixture.select_with_cache("host-a");
    let second = fixture.select_with_cache("host-b");
    let first = selected(first);
    assert_eq!(first, selected(second));
    assert!(first.starts_with("alien-cache-v1-"));
    let state = fixture.state();
    assert_eq!(state["initialMisses"], 2);
    assert_eq!(state["creates"].as_array().unwrap().len(), 2);
    assert_eq!(
        state["creates"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|create| create["success"] == true)
            .count(),
        1
    );
    assert_eq!(state["builders"], json!([first]));
    assert!(fixture.directory.path().join("worker").exists());
}

#[test]
fn concurrent_in_process_builds_serialize_builder_bootstrap() {
    let fixture = DockerFixture::new("boot-race");
    let builder = selected(fixture.select_concurrent_in_process());
    assert!(builder.starts_with("alien-cache-v1-"));
    let state = fixture.state();
    assert_eq!(state["creates"].as_array().unwrap().len(), 1);
    assert_eq!(state["bootstraps"], 5);
    assert_eq!(state["maxConcurrentBootstraps"], 1);
    assert_eq!(state["builders"], json!([builder]));
    assert!(fixture.directory.path().join("worker").exists());
}

#[test]
fn concurrent_in_process_provider_builder_serializes_bootstrap() {
    let fixture = DockerFixture::new("provider-boot-race");
    assert_eq!(
        selected(fixture.select_concurrent_in_process()),
        "provider-owned"
    );
    let state = fixture.state();
    assert!(state["creates"].as_array().unwrap().is_empty());
    assert_eq!(state["bootstraps"], 5);
    assert_eq!(state["maxConcurrentBootstraps"], 1);
    assert_eq!(state["builders"], json!(["provider-owned"]));
    assert!(fixture.directory.path().join("worker").exists());
}

#[test]
fn concurrent_same_host_processes_serialize_builder_bootstrap() {
    let fixture = DockerFixture::new("boot-race");
    let children: Vec<_> = (0..3).map(|_| fixture.select()).collect();
    let names: Vec<_> = children.into_iter().map(selected).collect();
    assert!(names[0].starts_with("alien-cache-v1-"));
    for name in &names[1..] {
        assert_eq!(name, &names[0]);
    }
    let state = fixture.state();
    assert_eq!(state["creates"].as_array().unwrap().len(), 1);
    assert_eq!(state["bootstraps"], 3);
    assert_eq!(state["maxConcurrentBootstraps"], 1);
    assert_eq!(state["builders"], json!([names[0]]));
    assert!(fixture.directory.path().join("worker").exists());
}

#[test]
fn selected_context_wins_over_ambient_docker_host() {
    let fixture = DockerFixture::new("context");
    let builder = selected(fixture.select());
    let state = fixture.state();
    assert_eq!(state["builders"], json!([builder]));
    assert_eq!(state["creates"][0]["endpoint"], "selected-context");
    assert!(state["calls"].as_array().unwrap().iter().any(|call| {
        call == &json!([
            "--context",
            "selected-context",
            "info",
            "--format",
            "{{.ID}}"
        ])
    }));
}

#[test]
fn missing_worker_is_recreated_without_replacing_builder() {
    let fixture = DockerFixture::new("default");
    let builder = selected(fixture.select());
    fs::remove_file(fixture.directory.path().join("worker")).unwrap();
    let before = fixture.state()["bootstraps"].as_u64().unwrap();
    assert_eq!(before, 1);
    assert_eq!(builder, selected(fixture.select()));
    let state = fixture.state();
    assert_eq!(state["creates"].as_array().unwrap().len(), 1);
    assert_eq!(state["builders"], json!([builder]));
    assert_eq!(state["bootstraps"].as_u64().unwrap(), before + 1);
    assert!(fixture.directory.path().join("worker").exists());
}

#[test]
fn selected_provider_builder_is_not_replaced() {
    let fixture = DockerFixture::new("provider");
    assert_eq!(selected(fixture.select()), "provider-owned");
    let state = fixture.state();
    assert_eq!(state["builders"], json!(["provider-owned"]));
    assert!(state["creates"].as_array().unwrap().is_empty());
    assert_eq!(state["bootstraps"], 1);
    assert_eq!(
        state["calls"],
        json!([
            ["buildx", "inspect"],
            ["buildx", "inspect", "--bootstrap", "provider-owned"]
        ])
    );
}

#[test]
fn old_provider_builder_is_rejected_without_replacing_it() {
    let fixture = DockerFixture::new("provider-old");
    let output = fixture.select().wait_with_output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("BuildKit >= 0.13"), "{stderr}");
    assert!(stderr.contains("v0.12.5"), "{stderr}");
    let state = fixture.state();
    assert_eq!(state["builders"], json!(["provider-owned"]));
    assert!(state["creates"].as_array().unwrap().is_empty());
    assert_eq!(state["bootstraps"], 1);
}
