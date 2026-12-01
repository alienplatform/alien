//! Which release a deployment should run, and sending a deployment there when
//! its report shows it settled on another one.
//!
//! A new release fans out once, when it is published, and skips deployments
//! that are still installing or updating. Those deployments settle on the
//! release they were started with, so every report that leaves one Running
//! with nothing queued is checked against the release it should run now.

use std::sync::Arc;

use alien_error::AlienError;

use crate::auth::Subject;
use crate::traits::{
    DeploymentRecord, DeploymentRouting, DeploymentStore, ReleaseChannelStore, ReleaseStore,
    DEFAULT_CHANNEL,
};

/// The stores that decide which release a deployment runs.
#[derive(Clone)]
pub struct ReleaseTargeting {
    pub release_store: Arc<dyn ReleaseStore>,
    /// `None` on a manager without release channels.
    pub channels: Option<Arc<dyn ReleaseChannelStore>>,
}

impl ReleaseTargeting {
    /// Queue an update when `record` settled Running on a release other than
    /// the one it should run. `record` is updated to match what was stored.
    pub async fn retarget_if_settled(
        &self,
        deployment_store: &dyn DeploymentStore,
        subject: &Subject,
        record: &mut DeploymentRecord,
    ) -> Result<(), AlienError> {
        retarget_if_settled(
            deployment_store,
            self.release_store.as_ref(),
            self.channels.as_deref(),
            subject,
            record,
        )
        .await
    }
}

/// The release a deployment should run, and the routing that choice rests on.
struct Selection {
    release_id: Option<String>,
    /// The channel and pin the choice was read from; `None` without channels.
    routing: Option<DeploymentRouting>,
}

async fn select_release(
    channels: Option<&dyn ReleaseChannelStore>,
    release_store: &dyn ReleaseStore,
    subject: &Subject,
    deployment: Option<&DeploymentRecord>,
) -> Result<Selection, AlienError> {
    let mut used_routing = None;
    if let Some(channels) = channels {
        let routing = match deployment {
            Some(deployment) => channels.deployment_routing(&deployment.id).await?,
            None => DeploymentRouting {
                channel: DEFAULT_CHANNEL.to_string(),
                pinned_release_id: None,
            },
        };
        let release_id = match &routing.pinned_release_id {
            Some(pinned) => Some(pinned.clone()),
            None => channels
                .get_channel(&routing.channel)
                .await?
                .and_then(|channel| channel.current_release_id),
        };
        if release_id.is_some() {
            return Ok(Selection {
                release_id,
                routing: Some(routing),
            });
        }
        if routing.channel != DEFAULT_CHANNEL {
            return Ok(Selection {
                release_id: None,
                routing: Some(routing),
            });
        }
        used_routing = Some(routing);
    } else if let Some(release_id) = deployment.and_then(|d| d.desired_release_id.as_deref()) {
        return Ok(Selection {
            release_id: Some(release_id.to_string()),
            routing: None,
        });
    }
    Ok(Selection {
        release_id: release_store.latest_release_id(subject).await?,
        routing: used_routing,
    })
}

/// The id of the release a deployment should run: its pin, else its channel's
/// release. A channel with no release yet sends nothing, so a deployment never
/// runs a release published to another channel; only the default channel falls
/// back to the latest release (a manager that had releases before it had
/// channels). Without channels, the release the manager already chose for it,
/// else the latest release. `deployment` is `None` for one being created,
/// which follows the default channel.
pub async fn release_id_for_deployment(
    channels: Option<&dyn ReleaseChannelStore>,
    release_store: &dyn ReleaseStore,
    subject: &Subject,
    deployment: Option<&DeploymentRecord>,
) -> Result<Option<String>, AlienError> {
    Ok(select_release(channels, release_store, subject, deployment)
        .await?
        .release_id)
}

/// The release a deployment should run, as a record. A store that routes
/// releases itself (a hosted control plane with its own channels and pins) is
/// asked for the deployment's release and never falls back to the latest one.
pub async fn release_for_deployment(
    channels: Option<&dyn ReleaseChannelStore>,
    release_store: &dyn ReleaseStore,
    subject: &Subject,
    deployment: Option<&DeploymentRecord>,
) -> Result<Option<crate::traits::ReleaseRecord>, AlienError> {
    if channels.is_none() && release_store.routes_deployment_releases() {
        if let Some(deployment) = deployment {
            return release_store
                .get_release_for_deployment(subject, deployment)
                .await;
        }
    }
    match release_id_for_deployment(channels, release_store, subject, deployment).await? {
        Some(id) => release_store.get_release(subject, &id).await,
        None => Ok(None),
    }
}

/// Queue an update when `record` is Running with nothing queued on a release
/// other than the one [`release_id_for_deployment`] picks. Runs on every report
/// that leaves a deployment Running, so it returns before any query unless the
/// deployment is settled.
pub async fn retarget_if_settled(
    deployment_store: &dyn DeploymentStore,
    release_store: &dyn ReleaseStore,
    channels: Option<&dyn ReleaseChannelStore>,
    subject: &Subject,
    record: &mut DeploymentRecord,
) -> Result<(), AlienError> {
    if record.status != "running" || record.desired_release_id.is_some() {
        return Ok(());
    }
    let Some(current) = record.current_release_id.clone() else {
        return Ok(());
    };
    let selection = select_release(channels, release_store, subject, Some(record)).await?;
    let Some(target) = selection.release_id else {
        return Ok(());
    };
    if target == current {
        return Ok(());
    }
    // A routing change since the choice was read means it may be stale. A store
    // that keeps routing next to the deployments checks it again in the write
    // itself; for any other store this is the only check, and a change landing
    // between it and the write still goes through.
    if let (Some(channels), Some(chosen)) = (channels, &selection.routing) {
        if channels.deployment_routing(&record.id).await? != *chosen {
            return Ok(());
        }
    }
    if deployment_store
        .retarget_settled_deployment(subject, &record.id, &current, &target, selection.routing)
        .await?
    {
        record.desired_release_id = Some(target);
        record.status = "update-pending".to_string();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use alien_core::Platform;
    use chrono::Utc;

    use super::*;
    use crate::traits::{release_store::MockReleaseStore, ReleaseRecord};

    fn release(id: &str) -> ReleaseRecord {
        ReleaseRecord {
            id: id.to_string(),
            workspace_id: "default".to_string(),
            project_id: "default".to_string(),
            stacks: HashMap::new(),
            signed_stacks: HashMap::new(),
            setup_templates: HashMap::new(),
            git_commit_sha: None,
            git_commit_ref: None,
            git_commit_message: None,
            created_at: Utc::now(),
        }
    }

    fn deployment_template() -> DeploymentRecord {
        DeploymentRecord {
            supplied_stacks: None,
            id: "deployment-1".to_string(),
            workspace_id: "default".to_string(),
            project_id: "default".to_string(),
            name: "deployment-1".to_string(),
            deployment_group_id: "group-1".to_string(),
            platform: Platform::Aws,
            deployment_protocol_version: 1,
            base_platform: None,
            status: "preflights-failed".to_string(),
            stack_settings: None,
            stack_state: None,
            environment_info: None,
            runtime_metadata: None,
            current_release_id: None,
            desired_release_id: None,
            configuration_revision: None,
            import_source: None,
            setup_method: None,
            setup_metadata: None,
            setup_target: None,
            setup_fingerprint: None,
            setup_drift_digest: None,
            setup_fingerprint_version: None,
            user_environment_variables: None,
            management_config: None,
            deployment_config: None,
            deployment_token: None,
            input_values: HashMap::new(),
            retry_requested: false,
            locked_by: None,
            locked_at: None,
            created_at: Utc::now(),
            updated_at: None,
            error: None,
        }
    }

    fn settled_deployment() -> DeploymentRecord {
        let mut record = deployment_template();
        record.status = "running".to_string();
        record.current_release_id = Some("rel_a".to_string());
        record.desired_release_id = None;
        record
    }

    /// A store that routes releases itself (channel on release A, newer
    /// unpromoted release B) answers with A. Asking for the latest release
    /// would panic: the mock has no expectation for it.
    #[tokio::test]
    async fn a_store_that_routes_releases_is_never_asked_for_the_latest() {
        let mut store = MockReleaseStore::new();
        store.expect_routes_deployment_releases().return_const(true);
        store
            .expect_get_release_for_deployment()
            .times(1)
            .returning(|_, _| Ok(Some(release("rel_a"))));
        let found = release_for_deployment(
            None,
            &store,
            &Subject::system(),
            Some(&settled_deployment()),
        )
        .await
        .unwrap();
        assert_eq!(found.unwrap().id, "rel_a");
    }

    /// A routed deployment with no release yet gets nothing, not the latest.
    #[tokio::test]
    async fn a_routed_deployment_without_a_release_gets_none() {
        let mut store = MockReleaseStore::new();
        store.expect_routes_deployment_releases().return_const(true);
        store
            .expect_get_release_for_deployment()
            .returning(|_, _| Ok(None));
        let found = release_for_deployment(
            None,
            &store,
            &Subject::system(),
            Some(&settled_deployment()),
        )
        .await
        .unwrap();
        assert!(found.is_none());
    }

    /// A standalone store keeps one release stream: the latest release.
    #[tokio::test]
    async fn a_standalone_store_still_uses_the_latest_release() {
        let mut store = MockReleaseStore::new();
        store
            .expect_routes_deployment_releases()
            .return_const(false);
        store
            .expect_latest_release_id()
            .returning(|_| Ok(Some("rel_b".to_string())));
        store
            .expect_get_release()
            .withf(|_, id| id == "rel_b")
            .returning(|_, _| Ok(Some(release("rel_b"))));
        let found = release_for_deployment(
            None,
            &store,
            &Subject::system(),
            Some(&settled_deployment()),
        )
        .await
        .unwrap();
        assert_eq!(found.unwrap().id, "rel_b");
    }
}
