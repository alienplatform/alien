//! Deployments whose stack inputs map one variable name twice, run through the manager's
//! deployment loop starting with both inputs answered and neither variable delivered.

use super::parity_tests::test_manager;
use super::{DeploymentLoop, ProcessOptions};
use crate::auth::Subject;
use crate::stores::sqlite::{SqliteDatabase, SqliteDeploymentStore};
use crate::traits::deployment_store::{
    CreateDeploymentParams, DeploymentFilter, DeploymentRecord, SuppliedStacks,
};
use crate::traits::DeploymentStore;
use alien_core::{
    PermissionProfile, Platform, ResourceLifecycle, Stack, StackInputDefinition, StackSettings,
    Worker, WorkerCode,
};
use serde_json::json;
use std::sync::Arc;

const COLLECTOR_KEY: &str = "value-for-collector";
const WEB_KEY: &str = "value-for-web";

/// Two Workers and two inputs. A deployment of the stack with `mapped` false has both answers
/// stored and no variable of either.
fn stack(mapped: bool, web_targets: &[&str]) -> Stack {
    let worker = |id: &str| {
        Worker::new(id.to_string())
            .code(WorkerCode::Image {
                image: "test:latest".to_string(),
            })
            .permissions("default".to_string())
            .build()
    };
    let input = |id: &str, env: serde_json::Value| -> StackInputDefinition {
        serde_json::from_value(json!({
            "id": id, "kind": "string", "providedBy": ["deployer"], "required": true,
            "label": id, "description": id,
            "env": if mapped { env } else { json!([]) },
        }))
        .unwrap()
    };
    let mut stack = Stack::new("app".to_string())
        .inputs(vec![
            input(
                "collectorKey",
                json!([{"name": "API_KEY", "targetResources": ["collector"]}]),
            ),
            input(
                "webKey",
                json!([
                    {"name": "API_KEY", "targetResources": web_targets},
                    {"name": "UPSTREAM_KEY", "targetResources": ["collector"]},
                ]),
            ),
        ])
        .add(worker("collector"), ResourceLifecycle::Live)
        .add(worker("web"), ResourceLifecycle::Live)
        .build();
    stack
        .permissions
        .profiles
        .insert("default".to_string(), PermissionProfile::new());
    stack
}

struct Harness {
    _temp: tempfile::TempDir,
    db: Arc<SqliteDatabase>,
    store: Arc<SqliteDeploymentStore>,
    deployment_loop: DeploymentLoop,
    id: String,
}

impl Harness {
    /// A deployment that runs `first`, with both inputs answered.
    async fn running(first: &Stack) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let (db, store, deployment_loop) = test_manager(temp.path(), |plain| plain).await;
        let id = store
            .create_deployment(
                &Subject::system(),
                CreateDeploymentParams {
                    name: "inputs".to_string(),
                    deployment_group_id: "dg_test".to_string(),
                    platform: Platform::Test,
                    deployment_protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
                    base_platform: None,
                    stack_settings: StackSettings {
                        deployment_model: alien_core::DeploymentModel::Push,
                        ..Default::default()
                    },
                    stack_state: None,
                    environment_variables: None,
                    public_subdomain: None,
                    input_values: [
                        ("collectorKey".to_string(), json!(COLLECTOR_KEY)),
                        ("webKey".to_string(), json!(WEB_KEY)),
                    ]
                    .into(),
                    setup_item: None,
                    deployment_token: None,
                },
            )
            .await
            .unwrap()
            .id;
        let harness = Self {
            _temp: temp,
            db,
            store,
            deployment_loop,
            id,
        };
        harness.step_until(first, "rel_one", "running").await;
        harness
    }

    async fn record(&self) -> DeploymentRecord {
        self.store
            .get_deployment(&Subject::system(), &self.id)
            .await
            .unwrap()
            .unwrap()
    }

    /// One tick of the loop against `stack`, released as `release`.
    async fn tick(&self, stack: &Stack, release: &str, options: ProcessOptions) {
        self.db
            .execute("UPDATE deployments SET next_step_after = NULL")
            .await
            .unwrap();
        let filter = DeploymentFilter {
            deployment_ids: Some(vec![self.id.clone()]),
            statuses: Some(vec![self.record().await.status]),
            ..Default::default()
        };
        let mut item = self
            .store
            .acquire(&Subject::system(), "manager-session", &filter, 1)
            .await
            .unwrap()
            .pop()
            .expect("the deployment has work");
        item.deployment.desired_release_id = Some(release.to_string());
        item.deployment.supplied_stacks = Some(SuppliedStacks {
            desired: Some(stack.clone()),
            current: None,
        });
        self.deployment_loop
            .process_deployment(
                item.deployment,
                item.execution_claim,
                "manager-session",
                options,
            )
            .await;
    }

    async fn step_until(&self, stack: &Stack, release: &str, status: &str) {
        for _ in 0..30 {
            self.tick(stack, release, ProcessOptions::deployment_tick())
                .await;
            if self.record().await.status == status {
                return;
            }
        }
        let record = self.record().await;
        panic!("stayed {} with {:?}", record.status, record.error);
    }

    async fn environment(&self, worker: &str, name: &str) -> Option<String> {
        let state = self.record().await.stack_state.expect("stack state");
        let config = state.resources[worker]
            .config
            .downcast_ref::<Worker>()
            .expect("worker");
        config.environment.get(name).cloned()
    }

    async fn error(&self) -> Option<(String, String)> {
        let error = self.record().await.error?;
        Some((
            error["code"].as_str().unwrap().to_string(),
            error["message"].as_str().unwrap().to_string(),
        ))
    }
}

/// Every way an owner moves a deployment on gives each workload its value, from the answers
/// that are already stored.
#[tokio::test]
async fn a_retry_a_redeploy_and_a_release_deliver_the_values_that_were_skipped() {
    let mapped = stack(true, &["web"]);
    for path in ["retry", "redeploy", "release"] {
        let harness = Harness::running(&stack(false, &["web"])).await;
        assert_eq!(harness.environment("collector", "API_KEY").await, None);
        let caller = Subject::system();
        let release = match path {
            "retry" => {
                harness
                    .db
                    .execute("UPDATE deployments SET status = 'update-failed'")
                    .await
                    .unwrap();
                harness
                    .store
                    .set_retry_requested(&caller, &harness.id)
                    .await
                    .unwrap();
                "rel_one"
            }
            "redeploy" => {
                harness
                    .store
                    .set_redeploy(&caller, &harness.id)
                    .await
                    .unwrap();
                "rel_one"
            }
            _ => "rel_two",
        };
        if path == "release" {
            harness
                .db
                .execute("UPDATE deployments SET status = 'update-pending'")
                .await
                .unwrap();
        }
        harness.step_until(&mapped, release, "running").await;

        assert_eq!(
            harness.environment("collector", "API_KEY").await.as_deref(),
            Some(COLLECTOR_KEY),
            "{path}"
        );
        assert_eq!(
            harness
                .environment("collector", "UPSTREAM_KEY")
                .await
                .as_deref(),
            Some(WEB_KEY),
            "{path}"
        );
        assert_eq!(
            harness.environment("web", "API_KEY").await.as_deref(),
            Some(WEB_KEY),
            "{path}"
        );
        assert_eq!(harness.environment("web", "UPSTREAM_KEY").await, None);
        assert_eq!(harness.error().await, None, "{path}");
    }
}

/// A conflict a Running deployment already has changes nothing until its owner updates it.
/// From then on the deployment keeps running and shows which inputs it runs without, until
/// the conflict is gone.
#[tokio::test]
async fn a_conflict_shows_on_the_deployment_from_its_next_update() {
    let conflicting = stack(true, &["web", "collect*"]);
    let harness = Harness::running(&stack(false, &["web"])).await;
    let before = harness.record().await;

    harness
        .tick(&conflicting, "rel_one", ProcessOptions::heartbeat_tick())
        .await;
    let checked = harness.record().await;
    assert_eq!(checked.status, "running");
    assert_eq!(checked.error, None);
    assert_eq!(
        harness.environment("collector", "API_KEY").await,
        None,
        "a check must not change a workload"
    );
    assert_eq!(
        before.runtime_metadata.unwrap().last_synced_env_vars_hash,
        checked.runtime_metadata.unwrap().last_synced_env_vars_hash
    );

    harness
        .store
        .set_redeploy(&Subject::system(), &harness.id)
        .await
        .unwrap();
    harness.step_until(&conflicting, "rel_one", "running").await;
    let shown = Some((
        "STACK_INPUTS_NOT_APPLIED".to_string(),
        "Some stack inputs are not applied to this deployment. Environment variable 'API_KEY' is \
         set by both stack input 'collectorKey' and stack input 'webKey' on workload 'collector'. \
         Use two variable names, or separate their targets if they overlap"
            .to_string(),
    ));
    assert_eq!(harness.error().await, shown);
    let stored = serde_json::to_string(&harness.record().await.error).unwrap();
    assert!(!stored.contains(COLLECTOR_KEY) && !stored.contains(WEB_KEY));

    // It stays over healthy checks, and the deployment stays Running.
    harness
        .tick(&conflicting, "rel_one", ProcessOptions::heartbeat_tick())
        .await;
    assert_eq!(harness.record().await.status, "running");
    assert_eq!(harness.error().await, shown);

    // A release without the conflict clears it.
    let fixed = stack(true, &["web"]);
    harness
        .store
        .set_redeploy(&Subject::system(), &harness.id)
        .await
        .unwrap();
    harness.step_until(&fixed, "rel_two", "running").await;
    assert_eq!(harness.error().await, None);
    assert_eq!(
        harness.environment("web", "API_KEY").await.as_deref(),
        Some(WEB_KEY)
    );
}

/// A retry is the owner's step, also when it only repeats a failed check.
#[tokio::test]
async fn a_conflict_shows_after_a_retry_of_a_failed_check() {
    let conflicting = stack(true, &["web", "collect*"]);
    let harness = Harness::running(&stack(false, &["web"])).await;
    harness
        .db
        .execute("UPDATE deployments SET status = 'refresh-failed'")
        .await
        .unwrap();
    harness
        .store
        .set_retry_requested(&Subject::system(), &harness.id)
        .await
        .unwrap();
    harness.step_until(&conflicting, "rel_one", "running").await;
    let (code, _) = harness.error().await.expect("the retry shows it");
    assert_eq!(code, "STACK_INPUTS_NOT_APPLIED");
}
