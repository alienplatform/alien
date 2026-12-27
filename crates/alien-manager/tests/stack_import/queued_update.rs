//! The setup of a waiting release registers over an update that is queued and hasn't begun
//! (ALIEN-10942).

use super::*;
use alien_manager::auth::{DeploymentCreateCtx, Subject};
use alien_manager::traits::{DeploymentGroupRecord, ProjectRecord, ReleaseRecord, TelemetrySignal};

/// Whether the stack rolls back (CloudFormation's registration names no release) or runs the
/// waiting release's setup (Terraform's names it): the queued update is gone and that release is
/// installed, with nothing left for setup to change.
#[tokio::test]
async fn the_waiting_releases_setup_replaces_a_queued_update() {
    for names_release in [false, true] {
        let (fixture, deployment_id, mut installed, next_release) =
            first_setup_while_a_release_waits(
                stack_with_storage("assets"),
                DeploymentStatus::UpdatePending,
            )
            .await;
        if names_release {
            installed.release_id = Some(next_release.clone());
        }
        let before = stored(&fixture, &deployment_id).await;
        assert_eq!(before.status, "update-pending");
        assert_ne!(before.current_release_id.as_ref(), Some(&next_release));
        assert!(before.stack_state.unwrap().resources.contains_key("extras"));
        let metadata = before.runtime_metadata.unwrap();
        assert!(metadata.setup_update_authorization.is_some());

        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
        assert_eq!(status, StatusCode::OK, "body = {json:#}");
        let after = stored(&fixture, &deployment_id).await;
        assert_eq!(after.current_release_id.as_ref(), Some(&next_release));
        assert_eq!(
            after.setup_fingerprint.as_ref(),
            Some(&installed.setup_fingerprint)
        );
        assert!(!after.stack_state.unwrap().resources.contains_key("extras"));
        let metadata = after.runtime_metadata.unwrap();
        assert!(metadata.setup_update_authorization.is_none());
        assert!(metadata.previous_setup.is_none());
        let prepared = serde_json::to_value(metadata.prepared_stack.unwrap()).unwrap();
        assert!(prepared["resources"].get("extras").is_none());
    }
}

/// C declined a gated resource and D turned it on. The stack returns to C's setup while a release
/// with that setup waits: that release is installed and the gate is declined again. Without the way
/// back, a setup run still never turns a yes into a no.
#[tokio::test]
async fn the_way_back_to_the_previous_setup_returns_its_gate_answers() {
    for way_back in [true, false] {
        let gated = stack_with_gated_storage("assets", "extras");
        let fixture = make_fixture(Some(gated.clone())).await;
        let mut installed =
            aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
        installed.setup_fingerprint = alien_cli_common::setup_fingerprint::setup_fingerprint(
            &serde_json::to_value(&gated).unwrap(),
            "aws",
        )
        .0;
        installed.input_values =
            HashMap::from([("extrasEnabled".to_string(), serde_json::json!(false))]);
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
        assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
        let deployment_id = serde_json::from_value::<StackImportResponse>(json)
            .unwrap()
            .deployment_id;
        let prepared = stored(&fixture, &deployment_id)
            .await
            .runtime_metadata
            .and_then(|metadata| metadata.prepared_stack)
            .unwrap();
        mark_imported_deployment_running(&fixture, &deployment_id, prepared).await;

        let mut update = aws_two_store_import_request("acme-prod", "us-east-1", "assets", "extras");
        update.release_id = Some(release(&fixture, gated.clone()).await);
        update.setup_fingerprint = "updated".to_string();
        update.input_values =
            HashMap::from([("extrasEnabled".to_string(), serde_json::json!(true))]);
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &update).await;
        assert_eq!(status, StatusCode::OK, "body = {json:#}");
        assert_eq!(answer(&fixture, &deployment_id).await, Some(true));

        let next_release = release(&fixture, gated).await;
        fixture
            .deployment_store
            .set_deployment_desired_release(&Subject::system(), &deployment_id, &next_release)
            .await
            .expect("the release waits");
        if !way_back {
            report_deployment(
                &fixture,
                &deployment_id,
                DeploymentStatus::UpdatePending,
                update.release_id.as_deref().unwrap(),
                |metadata| metadata.previous_setup.as_mut().unwrap().restored = true,
            )
            .await;
        }
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
        if way_back {
            assert_eq!(status, StatusCode::OK, "body = {json:#}");
            assert_eq!(answer(&fixture, &deployment_id).await, Some(false));
            let after = stored(&fixture, &deployment_id).await;
            assert_eq!(after.current_release_id, Some(next_release));
            assert_eq!(
                after.input_values.get("extrasEnabled"),
                Some(&serde_json::json!(false))
            );
            assert!(!after.stack_state.unwrap().resources.contains_key("extras"));
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "body = {json:#}");
            assert_eq!(json["code"], "FROZEN_GATE_ANSWER_CHANGED");
            assert_eq!(answer(&fixture, &deployment_id).await, Some(true));
        }
    }
}

/// The recorded answer of the gate `stack_with_gated_storage` declares.
async fn answer(fixture: &Fixture, deployment_id: &str) -> Option<bool> {
    let metadata = stored(fixture, deployment_id).await.runtime_metadata?;
    metadata
        .persisted_gate_answers
        .get("extrasEnabled")
        .copied()
}

async fn release(fixture: &Fixture, stack: Stack) -> String {
    fixture
        .state
        .release_store
        .create_release(
            &Subject::system(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(Platform::Aws, stack)]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap()
        .id
}

/// A step takes the queued update between the read and the write: the registration is answered as
/// retryable and writes nothing.
#[tokio::test]
async fn a_setup_over_a_queued_update_that_moved_is_retried_and_writes_nothing() {
    let (mut fixture, deployment_id, installed, _) = first_setup_while_a_release_waits(
        stack_with_storage("assets"),
        DeploymentStatus::UpdatePending,
    )
    .await;
    let before = stored(&fixture, &deployment_id).await;
    fixture.state.authz = Arc::new(RowMoves {
        db: fixture.db.clone(),
    });
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body = {json:#}");
    assert_eq!(json["code"], "IMPORTED_DEPLOYMENT_BUSY");
    assert_eq!(json["retryable"], true);
    let after = stored(&fixture, &deployment_id).await;
    assert_ne!(after.updated_at, before.updated_at, "the row moved");
    assert_eq!(after.current_release_id, before.current_release_id);
    assert_eq!(after.setup_fingerprint, before.setup_fingerprint);
    assert_eq!(after.runtime_metadata, before.runtime_metadata);
    assert_eq!(
        serde_json::to_value(&after.stack_state).unwrap(),
        serde_json::to_value(&before.stack_state).unwrap()
    );
}

/// Touches the row when the route asks whether it may import, which is after its read.
struct RowMoves {
    db: Arc<SqliteDatabase>,
}

impl Authz for RowMoves {
    fn can_import_setup(&self, s: &Subject, d: &DeploymentRecord) -> bool {
        futures::executor::block_on(async {
            self.db
                .conn()
                .lock()
                .await
                .execute(
                    "UPDATE deployments SET updated_at = '2030-01-01T00:00:00+00:00'",
                    (),
                )
                .await
        })
        .expect("the row is touched");
        OssAuthz.can_import_setup(s, d)
    }
    fn can_push_image(&self, s: &Subject, p: &ProjectRecord, r: &str) -> bool {
        OssAuthz.can_push_image(s, p, r)
    }
    fn can_create_release(&self, s: &Subject, p: &str) -> bool {
        OssAuthz.can_create_release(s, p)
    }
    fn can_read_release(&self, s: &Subject, r: &ReleaseRecord) -> bool {
        OssAuthz.can_read_release(s, r)
    }
    fn can_export_release(&self, s: &Subject, r: &ReleaseRecord) -> bool {
        OssAuthz.can_export_release(s, r)
    }
    fn can_create_deployment(&self, s: &Subject, c: DeploymentCreateCtx<'_>) -> bool {
        OssAuthz.can_create_deployment(s, c)
    }
    fn can_read_deployment(&self, s: &Subject, d: &DeploymentRecord) -> bool {
        OssAuthz.can_read_deployment(s, d)
    }
    fn can_update_deployment(&self, s: &Subject, d: &DeploymentRecord) -> bool {
        OssAuthz.can_update_deployment(s, d)
    }
    fn can_delete_deployment(&self, s: &Subject, d: &DeploymentRecord) -> bool {
        OssAuthz.can_delete_deployment(s, d)
    }
    fn can_create_deployment_group(&self, s: &Subject, p: &str) -> bool {
        OssAuthz.can_create_deployment_group(s, p)
    }
    fn can_read_deployment_group(&self, s: &Subject, g: &DeploymentGroupRecord) -> bool {
        OssAuthz.can_read_deployment_group(s, g)
    }
    fn can_update_deployment_group(&self, s: &Subject, g: &DeploymentGroupRecord) -> bool {
        OssAuthz.can_update_deployment_group(s, g)
    }
    fn can_delete_deployment_group(&self, s: &Subject, g: &DeploymentGroupRecord) -> bool {
        OssAuthz.can_delete_deployment_group(s, g)
    }
    fn can_dispatch_command(&self, s: &Subject, d: &DeploymentRecord) -> bool {
        OssAuthz.can_dispatch_command(s, d)
    }
    fn can_read_command(&self, s: &Subject, d: &DeploymentRecord) -> bool {
        OssAuthz.can_read_command(s, d)
    }
    fn can_read_command_context(
        &self,
        s: &Subject,
        c: &alien_commands::server::CommandAccessContext,
    ) -> bool {
        OssAuthz.can_read_command_context(s, c)
    }
    fn can_sync_deployment(&self, s: &Subject, d: &DeploymentRecord) -> bool {
        OssAuthz.can_sync_deployment(s, d)
    }
    fn can_acquire_deployments(&self, s: &Subject, d: &[DeploymentRecord]) -> bool {
        OssAuthz.can_acquire_deployments(s, d)
    }
    fn can_ingest_telemetry(&self, s: &Subject, t: TelemetrySignal) -> bool {
        OssAuthz.can_ingest_telemetry(s, t)
    }
    fn can_act_on_deployment(&self, s: &Subject, d: &DeploymentRecord) -> bool {
        OssAuthz.can_act_on_deployment(s, d)
    }
}
