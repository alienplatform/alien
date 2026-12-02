//! How fast the Kubernetes Container controller reacts to a bad rollout, on a disposable Kind
//! cluster. The controller waits up to 30 minutes for a new revision to become ready, but a pod
//! of the new revision that is clearly broken must fail the update within minutes, and one that is
//! only slow to start must not.
//!
//! `#[ignore]` because it needs a Kind cluster and `kubectl`:
//!
//! ```text
//! KUBECONFIG=/path/to/kind/kubeconfig \
//! ALIEN_ROLLOUT_KIND_CONTEXT=kind-<name> \
//! ALIEN_ROLLOUT_KIND_NAMESPACE=alien-rollout-<suffix> \
//! [ALIEN_ROLLOUT_KIND_IMAGE=<busybox image loaded into the nodes>] \
//!   cargo test -p alien-infra --features all-platforms --test kubernetes_rollout_fail_fast_kind \
//!   -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Each case installs a healthy Container, then updates it and drives the real controller step by
//! step, timing how long the update takes to end. The caller creates and deletes the namespace.
//! Every case prints a `ROLLOUT_KIND` line with the measured time and the controller's outcome.

#![cfg(feature = "kubernetes")]

use std::process::Command;
use std::time::{Duration, Instant};

use alien_core::{
    ClientConfig, Container, ContainerCode, ContainerSecurity, ContainerSecurityProfile,
    DeploymentConfig, EnvironmentVariablesSnapshot, ExternalBindings, KubernetesClientConfig,
    Platform, ResourceLifecycle, ResourceSpec, ResourceStatus, Stack, StackSettings, StackState,
};

/// An update that fails for good must end well inside this; the controller's own budget is 30
/// minutes.
const FAIL_FAST_BOUND: Duration = Duration::from_secs(5 * 60);
/// The most a case waits for any outcome (a broken fail-fast would otherwise run for 30 minutes).
const GIVE_UP: Duration = Duration::from_secs(8 * 60);

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name}"))
}

fn image() -> String {
    std::env::var("ALIEN_ROLLOUT_KIND_IMAGE").unwrap_or_else(|_| "busybox:1.37.0".to_string())
}

fn kubectl(namespace: &str, arguments: &[&str]) -> String {
    let output = Command::new("kubectl")
        .args(["-n", namespace])
        .args(arguments)
        .output()
        .expect("kubectl runs");
    assert!(
        output.status.success(),
        "kubectl {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn deployment_config() -> DeploymentConfig {
    DeploymentConfig::builder()
        .stack_settings(StackSettings::default())
        .environment_variables(EnvironmentVariablesSnapshot {
            variables: vec![],
            hash: String::new(),
            created_at: String::new(),
        })
        .allow_frozen_changes(false)
        .external_bindings(ExternalBindings::default())
        .manager_url("https://manager.example.test".to_string())
        .build()
}

/// A Container running `script` in `image`. The root filesystem is read-only except `/tmp`, an
/// emptyDir that lives as long as the pod, so a script can remember its earlier starts.
fn container(id: &str, image: &str, script: &str) -> Container {
    Container::new(id.to_string())
        .code(ContainerCode::Image {
            image: image.to_string(),
        })
        .cpu(ResourceSpec {
            min: "0.05".to_string(),
            desired: "0.05".to_string(),
        })
        .memory(ResourceSpec {
            min: "32Mi".to_string(),
            desired: "32Mi".to_string(),
        })
        .permissions("app".to_string())
        .command(vec!["sh".to_string(), "-c".to_string(), script.to_string()])
        .security(ContainerSecurity {
            profile: ContainerSecurityProfile::Restricted,
            run_as_user: Some(1000),
            run_as_group: Some(1000),
            read_only_root_filesystem: Some(true),
            writable_paths: vec![],
        })
        .build()
}

fn stack(container: Container) -> Stack {
    let mut profile = alien_core::PermissionProfile::new();
    profile.0.insert("*".to_string(), vec![]);
    Stack::new("rollout-kind".to_string())
        .permissions(alien_core::PermissionsConfig::new().with_profile("app", profile))
        .add(container, ResourceLifecycle::Live)
        .build()
}

struct Outcome {
    status: ResourceStatus,
    message: String,
    elapsed: Duration,
}

struct Case {
    id: &'static str,
    prefix: &'static str,
    client_config: ClientConfig,
    namespace: String,
}

impl Case {
    fn new(id: &'static str, prefix: &'static str) -> Self {
        let context = env("ALIEN_ROLLOUT_KIND_CONTEXT");
        assert!(
            context.starts_with("kind-"),
            "only Kind contexts are accepted"
        );
        let namespace = env("ALIEN_ROLLOUT_KIND_NAMESPACE");
        assert!(namespace.starts_with("alien-rollout-"));
        // The chart creates this account in a real install.
        let account = alien_core::kubernetes_service_account_name(prefix, "app");
        kubectl(&namespace, &["create", "serviceaccount", &account]);
        let client_config =
            ClientConfig::Kubernetes(Box::new(KubernetesClientConfig::Kubeconfig {
                kubeconfig_path: Some(env("KUBECONFIG")),
                context: Some(context),
                cluster: None,
                user: None,
                namespace: Some(namespace.clone()),
                additional_headers: None,
            }));
        Self {
            id,
            prefix,
            client_config,
            namespace,
        }
    }

    /// Drives the controller until the Container is Running or has failed, or `GIVE_UP` passes.
    async fn drive(&self, stack: &Stack, mut state: StackState) -> (StackState, Outcome) {
        let deployment = deployment_config();
        let executor = alien_infra::StackExecutor::builder(stack, self.client_config.clone())
            .deployment_config(&deployment)
            .lifecycle_filter(vec![ResourceLifecycle::Live])
            .build()
            .expect("executor");
        let started = Instant::now();
        loop {
            let step = executor.step(state).await.expect("step");
            state = step.next_state;
            let resource = &state.resources[self.id];
            let done = matches!(
                resource.status,
                ResourceStatus::Running
                    | ResourceStatus::ProvisionFailed
                    | ResourceStatus::UpdateFailed
            );
            if done || started.elapsed() > GIVE_UP {
                let outcome = Outcome {
                    status: resource.status,
                    message: resource
                        .error
                        .as_ref()
                        .map(|error| error.message.clone())
                        .unwrap_or_default(),
                    elapsed: started.elapsed(),
                };
                return (state, outcome);
            }
            tokio::time::sleep(Duration::from_millis(
                step.suggested_delay_ms.unwrap_or(500).min(5_000),
            ))
            .await;
        }
    }

    /// Installs `healthy` and then updates it to `next`; returns the update's outcome.
    async fn update(&self, healthy: Container, next: Container) -> Outcome {
        let _ = tracing_subscriber::fmt::try_init();
        let state = StackState::with_resource_prefix(Platform::Kubernetes, self.prefix.to_string());
        let (state, installed) = self.drive(&stack(healthy), state).await;
        assert_eq!(
            installed.status,
            ResourceStatus::Running,
            "the healthy release must install: {}",
            installed.message
        );
        println!(
            "ROLLOUT_KIND {}: healthy install took {:?}",
            self.id, installed.elapsed
        );
        let (_state, outcome) = self.drive(&stack(next), state).await;
        println!(
            "ROLLOUT_KIND {}: update ended {:?} after {:?}: {}",
            self.id, outcome.status, outcome.elapsed, outcome.message
        );
        println!(
            "ROLLOUT_KIND {} pods:\n{}",
            self.id,
            kubectl(&self.namespace, &["get", "pods", "-o", "wide"])
        );
        outcome
    }
}

const HEALTHY: &str = "exec sleep 3600";

#[tokio::test]
#[ignore = "requires a disposable Kind cluster and kubectl"]
async fn an_update_to_a_crash_looping_container_fails_within_minutes() {
    let case = Case::new("crashy", "rolloutcrash");
    let outcome = case
        .update(
            container("crashy", &image(), HEALTHY),
            container("crashy", &image(), "echo starting; exit 1"),
        )
        .await;
    assert_eq!(outcome.status, ResourceStatus::UpdateFailed);
    assert!(
        outcome.message.contains("crash-looping")
            || outcome.message.contains("CrashLoopBackOff"),
        "the failure names the crash loop: {}",
        outcome.message
    );
    assert!(
        outcome.elapsed < FAIL_FAST_BOUND,
        "failed after {:?}, not within {FAIL_FAST_BOUND:?}",
        outcome.elapsed
    );
}

/// Exits 1 on its first two starts and runs on its third. The marker files live in the pod's
/// emptyDir, so they survive the restarts of the container.
const SLOW_STARTER: &str = "if [ -f /tmp/second ]; then exec sleep 3600; \
     elif [ -f /tmp/first ]; then touch /tmp/second; echo second start fails; exit 1; \
     else touch /tmp/first; echo first start fails; exit 1; fi";

#[tokio::test]
#[ignore = "requires a disposable Kind cluster and kubectl"]
async fn an_update_to_a_container_that_fails_twice_then_runs_succeeds() {
    let case = Case::new("slow", "rolloutslow");
    let outcome = case
        .update(
            container("slow", &image(), HEALTHY),
            container("slow", &image(), SLOW_STARTER),
        )
        .await;
    assert_eq!(
        outcome.status,
        ResourceStatus::Running,
        "two failed starts are start-up trouble, not a crash loop: {}",
        outcome.message
    );
}

#[tokio::test]
#[ignore = "requires a disposable Kind cluster and kubectl"]
async fn an_update_to_an_image_that_cannot_be_pulled_fails_about_two_minutes_after_scheduling() {
    let case = Case::new("nopull", "rolloutpull");
    let outcome = case
        .update(
            container("nopull", &image(), HEALTHY),
            // `.invalid` never resolves (RFC 2606), so the pull fails at once and keeps backing off.
            container("nopull", "registry.invalid/alien/missing:1", HEALTHY),
        )
        .await;
    assert_eq!(outcome.status, ResourceStatus::UpdateFailed);
    assert!(
        outcome.message.contains("ImagePullBackOff") || outcome.message.contains("ErrImagePull"),
        "the failure names the pull: {}",
        outcome.message
    );
    assert!(
        outcome.elapsed >= Duration::from_secs(100),
        "an image pull may fail for a short outage first: {:?}",
        outcome.elapsed
    );
    assert!(
        outcome.elapsed < FAIL_FAST_BOUND,
        "failed after {:?}, not within {FAIL_FAST_BOUND:?}",
        outcome.elapsed
    );
}
