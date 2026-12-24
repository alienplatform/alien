//! A Helm install reports the setup its chart carries on every sync.
//!
//! The report is an observation, never a grant. The manager decides, from its
//! own record of the deployment and the release the chart names, whether the
//! installed chart completes a pending setup update. When it does, the manager
//! records the same one-shot [`SetupUpdateAuthorization`] a setup re-import
//! records, and the deployment's ordinary update applies it.
//!
//! A refusal never fails the sync: nothing is authorized, the deployment stays
//! paused, and the reason is kept on the deployment for its owner to read.

use alien_core::sync::InstalledSetup;
use alien_core::{
    Platform, ResourceLifecycle, SetupReportRefusal, SetupUpdateAuthorization, Stack,
};
use alien_error::{AlienError, Context};
use tracing::{info, warn};

use super::stack::{
    can_reconcile_after_import, drop_sizes_of_removed_containers, prepare_setup_stack,
    resolve_stack, PrepareSetupStack,
};
use super::sync::HelmRelease;
use super::AppState;
use crate::auth::{Scope, Subject};
use crate::traits::deployment_store::{
    DeploymentRecord, SetupLane, UpdateImportedDeploymentParams,
};

/// Whether a frozen resource of this type is realized in the cluster, with no cloud
/// credentials, so a `helm upgrade` alone carries a change to it. A compute cluster and a
/// sandbox always are: the chart renders the cluster, and a sandbox is a pod and gateway in the
/// cluster whatever cloud it runs in (setup emits no cloud resource for one on a Kubernetes
/// target, and its controller is always the Kubernetes one). A service account and a vault
/// are only without a base cloud (the Operator keeps the vault as Kubernetes Secrets); with
/// one, their controllers create a cloud identity or secret store, which needs cloud
/// credentials.
fn realized_in_the_cluster(resource_type: &str, base_platform: Option<Platform>) -> bool {
    match resource_type {
        "compute-cluster" | "sandbox" => true,
        "service-account" | "vault" => base_platform.is_none(),
        _ => false,
    }
}

/// What the manager does with one report.
#[derive(Debug, PartialEq)]
pub(super) enum ReportDecision {
    /// Nothing to do: the chart carries what the deployment already runs, or
    /// the deployment cannot take an authorization right now.
    NoOp,
    /// The chart cannot complete the update; the reason is shown to the owner.
    Refuse(String),
    /// The chart completes the update.
    Mint(SetupUpdateAuthorization),
}

/// Whether `subject` is the Operator of `deployment`. The only place that
/// decides who may send a setup report, so a narrower Operator credential can
/// replace the deployment token here without touching the rest.
pub(super) fn is_operator_of(subject: &Subject, deployment: &DeploymentRecord) -> bool {
    matches!(
        &subject.scope,
        Scope::Deployment { deployment_id, .. } if *deployment_id == deployment.id
    )
}

/// Decides what a report means for `deployment`.
///
/// `target` is the stack the reported release prepares to for this
/// deployment, with its recorded gate answers applied.
pub(super) fn decide(
    deployment: &DeploymentRecord,
    report: &InstalledSetup,
    target: &Stack,
    current_chart_version: Option<&str>,
) -> ReportDecision {
    let Some(metadata) = deployment.runtime_metadata.as_ref() else {
        return ReportDecision::NoOp;
    };
    let Some(baseline) = metadata.prepared_stack.as_ref() else {
        return ReportDecision::NoOp;
    };

    // The chart carries what the deployment already runs. Whatever the
    // deployment's status is, there is nothing for a report to change.
    let baseline_digest = baseline.setup_update_digest();
    let target_digest = target.setup_update_digest();
    if baseline_digest == target_digest {
        return ReportDecision::NoOp;
    }

    // Only the release the deployment is waiting for can complete its update.
    // With no release waiting there is no update to authorize. A chart that
    // differs then is a rollback to an older chart, which the Operator now
    // runs while the deployment's resources belong to the current release: the
    // owner must upgrade back to the current release's chart. A newer chart the
    // deployment has not been pointed at yet differs too, and the same
    // instruction applies until the deployment is pointed at it.
    let Some(waiting) = deployment.desired_release_id.as_deref() else {
        return match deployment.current_release_id.as_deref() {
            Some(current) if current != report.release_id => {
                let chart = current_chart_version
                    .map(|version| format!("chart version {version}"))
                    .unwrap_or_else(|| "the chart".to_string());
                ReportDecision::Refuse(format!(
                    "The installed chart (release {}) has a different setup than release {current}, which this deployment runs. Upgrade to {chart} for release {current}.",
                    report.release_id
                ))
            }
            _ => ReportDecision::NoOp,
        };
    };
    if waiting != report.release_id {
        return ReportDecision::Refuse(format!(
            "This chart is for release {}; the deployment is waiting for release {waiting}. Upgrade to the chart for release {waiting}.",
            report.release_id
        ));
    }

    // A protected Operator never takes a setup update authorization from the
    // manager, so minting one would tell the owner a chart upgrade completes an
    // update it cannot.
    if super::sync::is_protected(deployment) {
        return ReportDecision::Refuse(
            "This install runs protected: it applies only releases and configuration signed by its vendor, and a chart upgrade cannot authorize a setup change. Ask the vendor how to apply this release."
                .to_string(),
        );
    }

    // The first report on an existing Helm deployment records its lane; later
    // reports must stay in it.
    if let (Some(target_lane), Some(version)) = (
        deployment.setup_target.as_deref(),
        deployment.setup_fingerprint_version,
    ) {
        if target_lane != report.setup_target || version != report.setup_fingerprint_version {
            return ReportDecision::Refuse(
                "This chart was built for a different setup than the one installed. Upgrade with a chart from the same install channel."
                    .to_string(),
            );
        }
    }

    if let Some(reason) = changes_needing_cloud_setup(baseline, target, deployment.base_platform) {
        return ReportDecision::Refuse(format!(
            "{reason}. A Helm upgrade cannot apply this; run your cloud setup, then upgrade."
        ));
    }

    ReportDecision::Mint(SetupUpdateAuthorization {
        nonce: uuid::Uuid::new_v4().to_string(),
        baseline_frozen_digest: baseline_digest,
        target_frozen_digest: target_digest,
        release_id: report.release_id.clone(),
        setup_target: report.setup_target.clone(),
        setup_fingerprint: report.setup_fingerprint.clone(),
        setup_fingerprint_version: report.setup_fingerprint_version,
    })
}

/// The first change a Helm upgrade cannot carry, if any.
///
/// A Helm upgrade carries Kubernetes objects the chart renders. A change to a
/// resource that lives in the customer's cloud, to what the management
/// identity may do, or to the permissions of workloads that reach cloud
/// services, needs the cloud setup.
fn changes_needing_cloud_setup(
    baseline: &Stack,
    target: &Stack,
    base_platform: Option<Platform>,
) -> Option<String> {
    for (id, entry) in baseline.resources().chain(target.resources()) {
        if entry.lifecycle != ResourceLifecycle::Frozen {
            continue;
        }
        let installed = baseline.resources.get(id);
        let wanted = target.resources.get(id);
        let unchanged = match (installed, wanted) {
            (Some(a), Some(b)) => a.config == b.config && a.lifecycle == b.lifecycle,
            _ => false,
        };
        if unchanged {
            continue;
        }
        if !realized_in_the_cluster(entry.config.resource_type().as_ref(), base_platform) {
            return Some(format!(
                "This release adds or changes '{id}', which lives in your cloud account"
            ));
        }
    }
    // The management profile is held by a cloud identity; the chart renders nothing from it,
    // so with no base cloud there is nothing for a cloud setup to change.
    if base_platform.is_some() && baseline.permissions.management != target.permissions.management {
        return Some("This release changes what the management identity may do".to_string());
    }
    if base_platform.is_some() && baseline.permissions.profiles != target.permissions.profiles {
        return Some("This release changes cloud permissions".to_string());
    }
    None
}

/// Handles a report from the Operator of `deployment`. A report that cannot be
/// acted on never fails the sync that carried it. Returns whether the stored
/// deployment may differ from `deployment`, so the caller re-reads it only then.
pub(super) async fn handle_installed_setup(
    state: &AppState,
    subject: &Subject,
    deployment: &DeploymentRecord,
    report: &InstalledSetup,
) -> bool {
    if !is_operator_of(subject, deployment) {
        warn!(deployment_id = %deployment.id, "Ignoring a setup report from another subject");
        return false;
    }
    match apply_report(state, subject, deployment, report).await {
        Ok(wrote) => wrote,
        Err(error) => {
            warn!(deployment_id = %deployment.id, error = %error, "Could not process the installed setup report");
            false
        }
    }
}

async fn apply_report(
    state: &AppState,
    subject: &Subject,
    deployment: &DeploymentRecord,
    report: &InstalledSetup,
) -> Result<bool, AlienError> {
    // Only Helm installs report. Anything else on this field is ignored.
    if deployment.platform != Platform::Kubernetes {
        return Ok(false);
    }
    let (Some(settings), Some(stack_state), Some(metadata)) = (
        deployment.stack_settings.as_ref(),
        deployment.stack_state.as_ref(),
        deployment.runtime_metadata.as_ref(),
    ) else {
        return Ok(false);
    };

    // With no release waiting there is no update to authorize, so nothing in
    // the release is needed: an idle sync only records the Helm release name.
    let Some(waiting) = deployment.desired_release_id.as_deref() else {
        return record_without_waiting(state, subject, deployment, report, settings, stack_state)
            .await;
    };

    // Whether a chart can carry the waiting release depends on the release,
    // not on which chart reported, so it is recorded from the waiting
    // release's own target. A waiting release that is gone or cannot be
    // prepared carries no verdict. A store error says nothing about the
    // release, so it keeps the stored verdict and fails this report; the
    // next sync repeats it. A change is written alone; the report repeats on
    // the next sync and is handled against the updated record.
    let waiting_target =
        target_of_release(state, subject, deployment, settings, stack_state, waiting).await?;
    let required = waiting_target
        .as_ref()
        .ok()
        .and_then(|waiting_target| {
            let baseline = metadata.prepared_stack.as_ref()?;
            changes_needing_cloud_setup(baseline, waiting_target, deployment.base_platform)
        })
        .map(|reason| alien_core::CloudSetupRequired {
            release_id: waiting.to_string(),
            reason,
        });
    if required != metadata.cloud_setup_required {
        let mut next = metadata.clone();
        next.cloud_setup_required = required;
        return write(state, subject, deployment, report, next, false).await;
    }

    let target = if report.release_id == waiting {
        waiting_target
    } else {
        target_of_release(
            state,
            subject,
            deployment,
            settings,
            stack_state,
            &report.release_id,
        )
        .await?
    };
    let target = match target {
        Ok(target) => target,
        Err(reason) => return record_refusal(state, subject, deployment, report, reason).await,
    };

    match decide(deployment, report, &target, None) {
        ReportDecision::NoOp => record_match(state, subject, deployment, report, false).await,
        ReportDecision::Refuse(reason) => {
            record_refusal(state, subject, deployment, report, reason).await
        }
        ReportDecision::Mint(authorization) => {
            let already = metadata
                .setup_update_authorization
                .as_ref()
                .is_some_and(|existing| {
                    existing.release_id == authorization.release_id
                        && existing.baseline_frozen_digest == authorization.baseline_frozen_digest
                        && existing.target_frozen_digest == authorization.target_frozen_digest
                        && existing.setup_fingerprint == authorization.setup_fingerprint
                });
            // An update in flight finishes first; the report repeats every sync.
            if already || !can_reconcile_after_import(deployment) {
                return Ok(false);
            }
            info!(deployment_id = %deployment.id, release_id = %report.release_id, "Chart completes the setup update");
            let mut metadata = metadata.clone();
            metadata.setup_update_authorization = Some(authorization);
            metadata.setup_report_refusal = None;
            record_release(&mut metadata, report);
            write(state, subject, deployment, report, metadata, true).await
        }
    }
}

/// A report with no release waiting. It matches unless the installed chart's
/// setup differs from the current release's, as after `helm rollback` to an
/// older chart: then the refusal names the chart to upgrade back to.
async fn record_without_waiting(
    state: &AppState,
    subject: &Subject,
    deployment: &DeploymentRecord,
    report: &InstalledSetup,
    settings: &alien_core::StackSettings,
    stack_state: &alien_core::StackState,
) -> Result<bool, AlienError> {
    // A report for the current release, or one with the fingerprint the
    // deployment already holds, is the idle case: it needs no release read.
    let may_differ = deployment
        .current_release_id
        .as_deref()
        .is_some_and(|current| current != report.release_id)
        && deployment.setup_fingerprint.as_deref() != Some(report.setup_fingerprint.as_str());
    if may_differ {
        // A reported release that is unknown or cannot be prepared says
        // nothing about the setup, so it is treated as a match.
        if let Ok(target) = target_of_release(
            state,
            subject,
            deployment,
            settings,
            stack_state,
            &report.release_id,
        )
        .await?
        {
            let current_chart = current_chart_version(state, subject, deployment).await;
            if let ReportDecision::Refuse(reason) =
                decide(deployment, report, &target, current_chart.as_deref())
            {
                return record_refusal(state, subject, deployment, report, reason).await;
            }
        }
    }
    record_match(state, subject, deployment, report, true).await
}

/// The chart version this manager serves for the deployment's current release.
async fn current_chart_version(
    state: &AppState,
    subject: &Subject,
    deployment: &DeploymentRecord,
) -> Option<String> {
    let current = deployment.current_release_id.as_deref()?;
    let release = state
        .release_store
        .get_release(subject, current)
        .await
        .ok()??;
    super::charts::served_chart_version(state, subject, &release).await
}

/// The stack `release_id` prepares to for this deployment, or the reason it
/// cannot be prepared. The outer error is a failure to read the release, which
/// says nothing about the release itself.
async fn target_of_release(
    state: &AppState,
    subject: &Subject,
    deployment: &DeploymentRecord,
    settings: &alien_core::StackSettings,
    stack_state: &alien_core::StackState,
    release_id: &str,
) -> Result<Result<Stack, String>, AlienError> {
    let release = state
        .release_store
        .get_release(subject, release_id)
        .await
        .context(crate::error::ErrorData::InternalError {
            message: format!("Could not read release {release_id}"),
        })
        .map_err(|error| error.into_generic())?;
    let Some(release) = release else {
        return Ok(Err(format!(
            "Release {release_id} is unknown. Upgrade to the chart version the deployment is waiting for."
        )));
    };
    Ok(prepare_target(&release, deployment, settings, stack_state)
        .await
        .map_err(|error| error.to_string()))
}

/// The chart matches what runs, or no update waits: a stale refusal no longer
/// applies, and the Helm release the report names is recorded. With no release
/// waiting (`no_release_waits`) the cloud setup verdict no longer applies
/// either; otherwise it stays, as it belongs to the waiting release. Writes
/// only when something changed.
async fn record_match(
    state: &AppState,
    subject: &Subject,
    deployment: &DeploymentRecord,
    report: &InstalledSetup,
    no_release_waits: bool,
) -> Result<bool, AlienError> {
    let Some(metadata) = deployment.runtime_metadata.as_ref() else {
        return Ok(false);
    };
    let mut next = metadata.clone();
    next.setup_report_refusal = None;
    if no_release_waits {
        next.cloud_setup_required = None;
    }
    let release_changed = record_release(&mut next, report);
    if release_changed
        || metadata.setup_report_refusal.is_some()
        || (no_release_waits && metadata.cloud_setup_required.is_some())
    {
        return write(state, subject, deployment, report, next, false).await;
    }
    Ok(false)
}

/// The stack the reported release installs for this deployment: the same
/// preparation a setup re-import does, with the deployment's recorded gate
/// answers.
async fn prepare_target(
    release: &crate::traits::ReleaseRecord,
    deployment: &DeploymentRecord,
    settings: &alien_core::StackSettings,
    stack_state: &alien_core::StackState,
) -> Result<Stack, AlienError> {
    let source = resolve_stack(release, deployment.platform).map_err(|e| e.into_generic())?;
    let persisted = deployment
        .runtime_metadata
        .as_ref()
        .map(|metadata| metadata.persisted_gate_answers.clone())
        .unwrap_or_default();
    let frozen_gating = alien_deployment::frozen_gating_inputs(source, deployment.platform);
    let existing_resource_ids = stack_state
        .resources
        .iter()
        .filter(|(_, resource)| resource.status != alien_core::ResourceStatus::Deleted)
        .map(|(id, _)| id.clone())
        .collect();
    // The report carries no inputs, so answers are what the deployment holds:
    // a frozen gate is answered once, and a stored value that contradicts its
    // answer is refused, as on CloudFormation.
    let mut answers = persisted;
    answers.extend(
        alien_deployment::enforce_frozen_gate_fixity(alien_deployment::FrozenGateFixityCheck {
            persisted: &answers,
            stack: source,
            still_frozen_gating: &frozen_gating,
            existing_resource_ids: &existing_resource_ids,
            input_values: &deployment.input_values,
        })
        .map_err(|e| e.into_generic())?,
    );

    let mut settings = settings.clone();
    // The cluster's install-time fields (namespace, ownership, cloud) come from
    // the Operator's own settings, which the manager does not store. Take them
    // from the baseline this target is compared with, so they never read as a
    // change.
    if let Some(cluster) = installed_cluster_settings(deployment, &settings) {
        match settings.kubernetes.as_mut() {
            Some(kubernetes) => kubernetes.cluster = Some(cluster),
            None => {
                settings.kubernetes = Some(alien_core::KubernetesSettings {
                    cluster: Some(cluster),
                    exposure: None,
                })
            }
        }
    }
    let stripped = alien_deployment::strip_frozen_declines_with_compute_settings(
        source.clone(),
        &answers,
        &frozen_gating,
        settings.compute.as_mut(),
        deployment.platform,
    );
    if let Some(compute) = settings.compute.as_mut() {
        drop_sizes_of_removed_containers(compute, &stripped);
    }
    let prepared = prepare_setup_stack(
        stripped,
        &PrepareSetupStack {
            platform: deployment.platform,
            base_platform: deployment.base_platform,
            deployment_name: &deployment.name,
            management_config: deployment.management_config.as_ref(),
            // A deployment installed with the quota API keeps it, as a setup
            // re-import does; otherwise the rebuilt target would drop a
            // resource the baseline holds and read as a cloud change.
            imported_quota_activation: stack_state.resources.contains_key("enable-cloud-quotas"),
            // A cluster the setup owns keeps the management identity setup delivered.
            imported_management_identity:
                alien_preflights::mutations::remote_stack_management::management_identity_installed(
                    &stack_state,
                ),
            deployment: None,
            predates_daemon_secrets_reader: false,
        },
        &settings,
    )
    .await
    .map_err(|e| e.into_generic())?;
    alien_deployment::strip_declined_live_resources(
        prepared,
        &deployment.input_values,
        &answers,
        &frozen_gating,
        deployment.platform,
    )
    .map_err(|e| e.into_generic())
}

/// The cluster settings the target is prepared with: the stored ones, with the
/// install-time fields they leave out taken from the baseline.
///
/// A Helm install stores no cluster settings. A Terraform setup stores the
/// cluster's ownership and no namespace. Either way the namespace the Operator
/// runs in is only in the baseline.
fn installed_cluster_settings(
    deployment: &DeploymentRecord,
    settings: &alien_core::StackSettings,
) -> Option<alien_core::KubernetesClusterSettings> {
    let stored = settings
        .kubernetes
        .as_ref()
        .and_then(|kubernetes| kubernetes.cluster.as_ref());
    if stored.is_some_and(|cluster| cluster.namespace.is_some()) {
        return None;
    }
    let baseline = deployment
        .runtime_metadata
        .as_ref()?
        .prepared_stack
        .as_ref()?;
    baseline.resources().find_map(|(_, entry)| {
        let cluster = entry
            .config
            .downcast_ref::<alien_core::KubernetesCluster>()?;
        Some(match stored {
            Some(stored) => alien_core::KubernetesClusterSettings {
                namespace: Some(cluster.namespace.clone()),
                ..stored.clone()
            },
            None => alien_core::KubernetesClusterSettings {
                ownership: cluster.ownership,
                namespace: Some(cluster.namespace.clone()),
                cloud: cluster.cloud.clone(),
            },
        })
    })
}

/// Records the Helm release the report names, so the exact upgrade command can
/// be shown. The names end up in a shell command the customer pastes, so a
/// value Helm and Kubernetes would not accept is dropped. Returns whether the
/// stored release changed.
fn record_release(metadata: &mut alien_core::RuntimeMetadata, report: &InstalledSetup) -> bool {
    let (Some(name), Some(namespace)) = (report.release_name.clone(), report.namespace.clone())
    else {
        return false;
    };
    if !(HelmRelease {
        name: name.clone(),
        namespace: namespace.clone(),
    })
    .is_valid()
    {
        return false;
    }
    let release = alien_core::InstalledHelmRelease { name, namespace };
    if metadata.installed_helm_release.as_ref() == Some(&release) {
        return false;
    }
    metadata.installed_helm_release = Some(release);
    true
}

/// Keeps the refusal on the deployment, once per distinct reason.
async fn record_refusal(
    state: &AppState,
    subject: &Subject,
    deployment: &DeploymentRecord,
    report: &InstalledSetup,
    reason: String,
) -> Result<bool, AlienError> {
    let Some(metadata) = deployment.runtime_metadata.as_ref() else {
        return Ok(false);
    };
    let mut metadata = metadata.clone();
    let release_changed = record_release(&mut metadata, report);
    if !release_changed
        && metadata
            .setup_report_refusal
            .as_ref()
            .is_some_and(|refusal| {
                refusal.reason == reason && refusal.reported_release_id == report.release_id
            })
    {
        return Ok(false);
    }
    warn!(deployment_id = %deployment.id, %reason, "Declined the installed setup report");
    metadata.setup_report_refusal = Some(SetupReportRefusal {
        reason,
        reported_release_id: report.release_id.clone(),
        at: chrono::Utc::now(),
    });
    write(state, subject, deployment, report, metadata, false).await
}

/// The store update a re-import makes, with the deployment's own state kept.
/// The lane is recorded here, from the first report that reaches a write.
async fn write(
    state: &AppState,
    subject: &Subject,
    deployment: &DeploymentRecord,
    report: &InstalledSetup,
    runtime_metadata: alien_core::RuntimeMetadata,
    schedule_reconciliation: bool,
) -> Result<bool, AlienError> {
    let (Some(stack_settings), Some(stack_state)) = (
        deployment.stack_settings.clone(),
        deployment.stack_state.clone(),
    ) else {
        return Ok(false);
    };
    // A refused chart's fingerprint is not stored as the deployment's: the next
    // report would match it and clear the refusal while the chart still differs.
    let chart_accepted = runtime_metadata.setup_report_refusal.is_none();
    let setup_lane = if deployment.setup_target.is_some() {
        // A write that issues no authorization records metadata, not a new
        // setup target. Resending the stored fingerprint would be checked
        // against the waiting release and rejected once that release differs,
        // so the stored lane is kept by leaving it out.
        schedule_reconciliation.then(|| SetupLane {
            target: deployment.setup_target.clone().unwrap_or_default(),
            fingerprint: report.setup_fingerprint.clone(),
            fingerprint_version: deployment.setup_fingerprint_version.unwrap_or_default(),
        })
    } else if schedule_reconciliation || chart_accepted {
        Some(SetupLane {
            target: report.setup_target.clone(),
            fingerprint: report.setup_fingerprint.clone(),
            fingerprint_version: report.setup_fingerprint_version,
        })
    } else {
        // No lane yet and the chart is refused: there is no fingerprint to
        // record, so none of the lane is.
        None
    };
    let result = state
        .deployment_store
        .update_imported_stack_state(
            subject,
            &deployment.id,
            UpdateImportedDeploymentParams {
                stack_settings,
                stack_state,
                environment_info: deployment.environment_info.clone(),
                runtime_metadata,
                setup_metadata: deployment.setup_metadata.clone(),
                current_release_id: None,
                setup_lane,
                activation_status: None,
                schedule_reconciliation,
                expected_updated_at: deployment.updated_at,
                input_values: deployment.input_values.clone(),
            },
        )
        .await;
    match result {
        Ok(_) => Ok(true),
        // A checkpoint or settings change landed after the record was read.
        // Nothing was written; the report repeats on the next sync.
        Err(error) if error.code == "DEPLOYMENT_CHANGED_CONCURRENTLY" => {
            info!(deployment_id = %deployment.id, "Deployment changed while handling the setup report; the next report retries");
            // Nothing was written, but the stored record is newer than the
            // caller's copy, so the caller must re-read it.
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::routes::charts::{self, ChartSettings};
    use crate::stores::sqlite::{SqliteDatabase, SqliteDeploymentStore, SqliteReleaseStore};
    use crate::traits::{
        CreateDeploymentGroupParams, CreateImportedDeploymentParams, CreateReleaseParams,
        DeploymentStore, ReleaseStore,
    };
    use alien_core::{
        permissions::PermissionProfile, ManagementPermissions, RuntimeMetadata, ServiceAccount,
        StackState, Storage, Vault,
    };
    use axum::{body::to_bytes, http::Method};
    use chrono::Utc;
    use std::{collections::BTreeMap, sync::Arc};

    pub(in crate::routes) fn baseline() -> Stack {
        Stack::new("app".to_string())
            .add(
                ServiceAccount::new("execution-sa".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build()
    }

    fn with_service_account(stack: &Stack) -> Stack {
        let mut next = stack.clone();
        next.resources.extend(
            Stack::new("extra".to_string())
                .add(
                    ServiceAccount::new("reader-sa".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .build()
                .resources,
        );
        next
    }

    fn with_vault(stack: &Stack) -> Stack {
        let mut next = stack.clone();
        next.resources.extend(
            Stack::new("extra".to_string())
                .add(
                    Vault::new("secrets".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .build()
                .resources,
        );
        next
    }

    fn with_management_grant(stack: &Stack) -> Stack {
        let mut next = stack.clone();
        next.permissions.management = ManagementPermissions::Extend(
            PermissionProfile::new().resource("secrets", ["vault/management"]),
        );
        next
    }

    fn with_storage(stack: &Stack) -> Stack {
        let mut next = stack.clone();
        next.resources.extend(
            Stack::new("extra".to_string())
                .add(
                    Storage::new("archive".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .build()
                .resources,
        );
        next
    }

    pub(in crate::routes) fn deployment(prepared: Stack) -> DeploymentRecord {
        DeploymentRecord {
            supplied_stacks: None,
            id: "dep_1".to_string(),
            workspace_id: "workspace".to_string(),
            project_id: "project".to_string(),
            name: "acme".to_string(),
            deployment_group_id: "group".to_string(),
            platform: Platform::Kubernetes,
            deployment_protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            base_platform: None,
            status: "update-failed".to_string(),
            stack_settings: Some(Default::default()),
            stack_state: Some(StackState::new(Platform::Kubernetes)),
            environment_info: None,
            runtime_metadata: Some(RuntimeMetadata {
                prepared_stack: Some(prepared),
                ..RuntimeMetadata::default()
            }),
            current_release_id: Some("rel_1".to_string()),
            desired_release_id: Some("rel_2".to_string()),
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
            input_values: Default::default(),
            retry_requested: false,
            locked_by: None,
            locked_at: None,
            created_at: Utc::now(),
            updated_at: None,
            error: None,
        }
    }

    fn report(release_id: &str) -> InstalledSetup {
        InstalledSetup {
            release_id: release_id.to_string(),
            setup_target: "helm".to_string(),
            setup_fingerprint: "fp_2".to_string(),
            setup_fingerprint_version: 1,
            release_name: None,
            namespace: None,
        }
    }

    fn release_record(stack: Stack) -> crate::traits::ReleaseRecord {
        crate::traits::ReleaseRecord {
            id: "rel_2".to_string(),
            workspace_id: "workspace".to_string(),
            project_id: "project".to_string(),
            stacks: std::collections::HashMap::from([(Platform::Kubernetes, stack)]),
            signed_stacks: Default::default(),
            setup_templates: Default::default(),
            git_commit_sha: None,
            git_commit_ref: None,
            git_commit_message: None,
            created_at: Utc::now(),
        }
    }

    /// A size stays saved after a release removes its container; the chart still installs.
    #[tokio::test]
    async fn a_saved_size_of_a_container_the_release_removed_does_not_refuse_the_target() {
        let mut settings = alien_core::StackSettings::default();
        settings.compute.get_or_insert_default().containers.insert(
            "retired".to_string(),
            alien_core::ContainerResourceSelection {
                memory: Some("2Gi".to_string()),
                ..Default::default()
            },
        );
        let target = prepare_target(
            &release_record(baseline()),
            &deployment(baseline()),
            &settings,
            &StackState::new(Platform::Kubernetes),
        )
        .await
        .expect("the target prepares");
        assert!(target.resources.contains_key("execution-sa"));
    }

    #[tokio::test]
    async fn a_gcp_deployment_installed_with_the_quota_api_keeps_it_in_the_target() {
        let source = baseline();
        let release = release_record(source.clone());
        let mut record = deployment(source.clone());
        record.base_platform = Some(Platform::Gcp);
        let settings = alien_core::StackSettings::default();

        let without = StackState::new(Platform::Kubernetes);
        let target = prepare_target(&release, &record, &settings, &without)
            .await
            .unwrap();
        assert!(!target.resources.contains_key("enable-cloud-quotas"));

        let mut installed = StackState::new(Platform::Kubernetes);
        installed.resources.insert(
            "enable-cloud-quotas".to_string(),
            alien_core::StackResourceState::new_pending(
                "service-activation".to_string(),
                alien_core::Resource::new(
                    alien_core::ServiceActivation::new("enable-cloud-quotas".to_string())
                        .service_name("cloudquotas.googleapis.com".to_string())
                        .build(),
                ),
                Some(ResourceLifecycle::Frozen),
                Vec::new(),
            ),
        );
        let target = prepare_target(&release, &record, &settings, &installed)
            .await
            .unwrap();
        assert!(target.resources.contains_key("enable-cloud-quotas"));
    }

    /// A Helm install keeps the chart's namespace in the Operator's own stack
    /// settings, so the prepared baseline holds the cluster in that namespace.
    /// The manager's stored settings carry no namespace. A release that only
    /// adds a permission grant must not read as a change to that cluster.
    #[tokio::test]
    async fn a_permission_only_release_on_a_chart_installed_in_its_own_namespace_mints() {
        permission_only_release_mints_with_stored_settings(None).await;
    }

    /// A Terraform setup registers the cluster's ownership and no namespace, so the
    /// stored settings name a cluster whose namespace is only in the Operator's settings.
    #[tokio::test]
    async fn a_permission_only_release_on_a_terraform_registered_cluster_mints() {
        permission_only_release_mints_with_stored_settings(Some(alien_core::KubernetesSettings {
            cluster: Some(alien_core::KubernetesClusterSettings {
                ownership: alien_core::KubernetesClusterOwnership::External,
                namespace: None,
                cloud: None,
            }),
            exposure: None,
        }))
        .await;
    }

    async fn permission_only_release_mints_with_stored_settings(
        stored_kubernetes: Option<alien_core::KubernetesSettings>,
    ) {
        use alien_core::{PermissionProfile, PermissionsConfig};

        let stack = |extra_grant: bool| {
            let mut execution = PermissionProfile::new().global(["storage/data-read"]);
            if extra_grant {
                execution = execution.global(["storage/data-write"]);
            }
            Stack::new("app".to_string())
                .add(
                    alien_core::Container::new("api".to_string())
                        .code(alien_core::ContainerCode::Image {
                            image: "app:latest".to_string(),
                        })
                        .cpu(alien_core::ResourceSpec {
                            min: "0.5".to_string(),
                            desired: "1".to_string(),
                        })
                        .memory(alien_core::ResourceSpec {
                            min: "512Mi".to_string(),
                            desired: "1Gi".to_string(),
                        })
                        .port(8080)
                        .permissions("execution".to_string())
                        .build(),
                    ResourceLifecycle::Live,
                )
                .permissions(PermissionsConfig::new().with_profile("execution", execution))
                .build()
        };
        let release = |id: &str, stack: Stack| crate::traits::ReleaseRecord {
            id: id.to_string(),
            workspace_id: "workspace".to_string(),
            project_id: "project".to_string(),
            stacks: std::collections::HashMap::from([(Platform::Kubernetes, stack)]),
            signed_stacks: Default::default(),
            setup_templates: Default::default(),
            git_commit_sha: None,
            git_commit_ref: None,
            git_commit_message: None,
            created_at: Utc::now(),
        };
        let installed = release("rel_1", stack(false));
        let waiting = release("rel_2", stack(true));

        let mut record = deployment(baseline());
        let stack_state = StackState::new(Platform::Kubernetes);
        // What the Operator prepared at install: its settings carry the
        // namespace the chart runs in.
        let operator_settings = alien_core::StackSettings {
            kubernetes: Some(alien_core::KubernetesSettings {
                cluster: Some(alien_core::KubernetesClusterSettings {
                    ownership: alien_core::KubernetesClusterOwnership::External,
                    namespace: Some("product".to_string()),
                    cloud: None,
                }),
                exposure: None,
            }),
            ..Default::default()
        };
        let prepared = prepare_target(&installed, &record, &operator_settings, &stack_state)
            .await
            .unwrap();
        record.runtime_metadata.as_mut().unwrap().prepared_stack = Some(prepared.clone());

        // What the manager rebuilds from the settings it stores.
        let mut stored_settings = record.stack_settings.clone().unwrap();
        assert!(stored_settings.kubernetes.is_none());
        stored_settings.kubernetes = stored_kubernetes;
        let target = prepare_target(&waiting, &record, &stored_settings, &stack_state)
            .await
            .unwrap();

        let cluster =
            |stack: &Stack| serde_json::to_value(&stack.resources["kubernetes"].config).unwrap();
        assert_eq!(
            cluster(&prepared),
            cluster(&target),
            "the cluster resource differs between the baseline and the rebuilt target"
        );
        assert_eq!(
            changes_needing_cloud_setup(&prepared, &target, record.base_platform),
            None
        );
        let decision = decide(&record, &report("rel_2"), &target, None);
        assert!(
            matches!(decision, ReportDecision::Mint(_)),
            "expected a mint, got {decision:?}"
        );
    }

    #[test]
    fn a_stored_cluster_without_a_namespace_takes_it_from_the_baseline() {
        let cluster = |namespace: &str| {
            Stack::new("app".to_string())
                .add(
                    alien_core::KubernetesCluster::new("kubernetes".to_string())
                        .provider(alien_core::KubernetesClusterProvider::Generic)
                        .ownership(alien_core::KubernetesClusterOwnership::Existing)
                        .namespace(namespace.to_string())
                        .heartbeat_mode(alien_core::KubernetesHeartbeatMode::KubernetesApi)
                        .build(),
                    ResourceLifecycle::Frozen,
                )
                .build()
        };
        let settings = |namespace: Option<&str>| alien_core::StackSettings {
            kubernetes: Some(alien_core::KubernetesSettings {
                cluster: Some(alien_core::KubernetesClusterSettings {
                    ownership: alien_core::KubernetesClusterOwnership::Existing,
                    namespace: namespace.map(str::to_string),
                    cloud: None,
                }),
                exposure: None,
            }),
            ..Default::default()
        };
        for namespace in ["default", "product"] {
            let record = deployment(cluster(namespace));
            let filled = installed_cluster_settings(&record, &settings(None)).unwrap();
            assert_eq!(filled.namespace.as_deref(), Some(namespace));
            assert_eq!(
                filled.ownership,
                alien_core::KubernetesClusterOwnership::Existing
            );
            // A namespace the settings name is never overridden.
            assert!(installed_cluster_settings(&record, &settings(Some("named"))).is_none());
        }
    }

    #[test]
    fn the_reported_release_is_recorded_only_when_helm_would_accept_it() {
        let named = |name: &str, namespace: &str| InstalledSetup {
            release_name: Some(name.to_string()),
            namespace: Some(namespace.to_string()),
            ..report("rel_2")
        };
        let mut metadata = RuntimeMetadata::default();
        assert!(record_release(&mut metadata, &named("shop", "apps")));
        assert!(!record_release(&mut metadata, &named("shop", "apps")));
        // A name that would put shell syntax into the pasted command is dropped.
        assert!(!record_release(
            &mut metadata,
            &named("x; rm -rf ~", "apps")
        ));
        assert!(!record_release(&mut metadata, &named("shop", "$(id)")));
        assert!(!record_release(&mut metadata, &report("rel_2")));
        let release = metadata.installed_helm_release.unwrap();
        assert_eq!(
            (release.name.as_str(), release.namespace.as_str()),
            ("shop", "apps")
        );
    }

    #[test]
    fn a_chart_that_adds_a_chart_rendered_resource_mints_for_exactly_that_change() {
        let installed = baseline();
        let target = with_service_account(&installed);
        let decision = decide(
            &deployment(installed.clone()),
            &report("rel_2"),
            &target,
            None,
        );

        let ReportDecision::Mint(authorization) = decision else {
            panic!("expected a mint, got {decision:?}");
        };
        assert_eq!(
            authorization.baseline_frozen_digest,
            installed.setup_update_digest()
        );
        assert_eq!(
            authorization.target_frozen_digest,
            target.setup_update_digest()
        );
        assert_eq!(authorization.release_id, "rel_2");
        assert_eq!(authorization.setup_fingerprint, "fp_2");
    }

    #[test]
    fn a_protected_install_is_refused_because_its_operator_ignores_the_authorization() {
        let installed = baseline();
        let target = with_service_account(&installed);
        let mut protected = deployment(installed);
        protected.stack_settings = Some(alien_core::StackSettings {
            signing: Some(alien_core::StackSigning {
                fingerprint: format!("SHA256:{}", "0".repeat(64)),
                channel: "production".to_string(),
            }),
            ..Default::default()
        });

        let decision = decide(&protected, &report("rel_2"), &target, None);

        assert!(
            matches!(&decision, ReportDecision::Refuse(reason) if reason.contains("protected")),
            "expected a refusal, got {decision:?}"
        );
    }

    #[test]
    fn a_chart_carrying_what_already_runs_does_nothing_whatever_the_status() {
        let installed = baseline();
        for status in ["running", "updating", "update-failed", "update-pending"] {
            let mut record = deployment(installed.clone());
            record.status = status.to_string();
            assert_eq!(
                decide(&record, &report("rel_2"), &installed, None),
                ReportDecision::NoOp,
                "status {status}"
            );
        }
    }

    #[test]
    fn a_chart_for_an_older_release_after_a_rollback_is_refused_with_the_current_chart() {
        // The deployment runs rel_1 with nothing waiting; the Operator was
        // rolled back to a chart whose setup differs from rel_1's.
        let installed = baseline();
        let rolled_back = with_service_account(&installed);
        let mut record = deployment(installed);
        record.desired_release_id = None;
        record.status = "running".to_string();
        let ReportDecision::Refuse(reason) =
            decide(&record, &report("rel_0"), &rolled_back, Some("1.0.3"))
        else {
            panic!("a rollback across a setup change must be recorded, not ignored");
        };
        assert!(
            reason.contains("1.0.3") && reason.contains("rel_1") && reason.contains("rel_0"),
            "{reason}"
        );
    }

    #[test]
    fn a_chart_for_the_current_release_while_no_release_waits_mints_nothing() {
        let installed = baseline();
        let target = with_service_account(&installed);
        let mut record = deployment(installed);
        record.desired_release_id = None;
        record.status = "running".to_string();
        assert_eq!(
            decide(&record, &report("rel_1"), &target, None),
            ReportDecision::NoOp
        );
    }

    #[test]
    fn a_chart_for_an_older_release_is_refused_with_the_release_to_use() {
        let installed = baseline();
        let target = with_service_account(&installed);
        let ReportDecision::Refuse(reason) =
            decide(&deployment(installed), &report("rel_0"), &target, None)
        else {
            panic!("expected a refusal");
        };
        assert!(
            reason.contains("rel_0") && reason.contains("rel_2"),
            "{reason}"
        );
    }

    #[test]
    fn a_change_that_lives_in_the_cloud_is_refused_with_the_cloud_setup_message() {
        let installed = baseline();
        let target = with_storage(&installed);
        let ReportDecision::Refuse(reason) =
            decide(&deployment(installed), &report("rel_2"), &target, None)
        else {
            panic!("expected a refusal");
        };
        assert!(reason.contains("archive"), "{reason}");
        assert!(
            reason.contains("run your cloud setup, then upgrade"),
            "{reason}"
        );
    }

    /// The release a sandbox app ships, with its one Frozen sandbox set to `egress`.
    fn sandbox_release(egress: alien_core::SandboxEgress) -> crate::traits::ReleaseRecord {
        let stack = Stack::new("app".to_string())
            .add(
                alien_core::Sandbox::new("agents".to_string())
                    .code(alien_core::SandboxCode::Image {
                        image: "python:3.13-slim".to_string(),
                        bundled_from: None,
                    })
                    .egress(egress)
                    .lifecycle(alien_core::SandboxLifecyclePolicy {
                        max_lifetime_seconds: None,
                        idle_pause_seconds: None,
                        ..Default::default()
                    })
                    .build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        crate::traits::ReleaseRecord {
            id: "rel_2".to_string(),
            workspace_id: "workspace".to_string(),
            project_id: "project".to_string(),
            stacks: std::collections::HashMap::from([(Platform::Kubernetes, stack)]),
            signed_stacks: Default::default(),
            setup_templates: Default::default(),
            git_commit_sha: None,
            git_commit_ref: None,
            git_commit_message: None,
            created_at: Utc::now(),
        }
    }

    /// Switching a Frozen sandbox's egress between `none` and `internet` changes what the
    /// preflights add around it (the gateway and its links). Both stacks are what the manager
    /// prepares, not hand-built, and a chart upgrade alone carries the switch: nothing in
    /// the change lives in a cloud account.
    #[tokio::test]
    async fn a_frozen_sandbox_switching_egress_either_way_is_a_chart_upgrade() {
        use alien_core::SandboxEgress::{Internet, None as NoEgress};

        let settings = alien_core::StackSettings::default();
        let state = StackState::new(Platform::Kubernetes);
        for (from, to) in [(Internet, NoEgress), (NoEgress, Internet)] {
            let mut record = deployment(baseline());
            let prepared = prepare_target(&sandbox_release(from), &record, &settings, &state)
                .await
                .unwrap();
            record.runtime_metadata.as_mut().unwrap().prepared_stack = Some(prepared);
            let target = prepare_target(&sandbox_release(to), &record, &settings, &state)
                .await
                .unwrap();
            let decision = decide(&record, &report("rel_2"), &target, None);
            assert!(
                matches!(decision, ReportDecision::Mint(_)),
                "expected a mint, got {decision:?}"
            );
        }
    }

    #[test]
    fn a_sandbox_is_realized_in_the_cluster_on_every_base_cloud() {
        for base in [
            None,
            Some(Platform::Aws),
            Some(Platform::Gcp),
            Some(Platform::Azure),
        ] {
            assert!(realized_in_the_cluster("sandbox", base));
        }
    }

    #[test]
    fn a_vault_added_or_removed_without_a_base_cloud_is_a_chart_upgrade() {
        // Without a base cloud the Operator keeps the vault as Kubernetes Secrets, so there is
        // nothing in a cloud account to create or delete.
        let without = baseline();
        let with = with_vault(&without);
        for (installed, target) in [(&without, &with), (&with, &without)] {
            let decision = decide(
                &deployment(installed.clone()),
                &report("rel_2"),
                target,
                None,
            );
            let ReportDecision::Mint(authorization) = decision else {
                panic!("expected a mint, got {decision:?}");
            };
            assert_eq!(
                authorization.target_frozen_digest,
                target.setup_update_digest()
            );
        }
    }

    #[test]
    fn a_vault_added_or_removed_on_a_base_cloud_still_needs_the_cloud_setup() {
        let without = baseline();
        let with = with_vault(&without);
        for (installed, target) in [(&without, &with), (&with, &without)] {
            let mut on_cloud = deployment(installed.clone());
            on_cloud.base_platform = Some(Platform::Aws);
            let ReportDecision::Refuse(reason) = decide(&on_cloud, &report("rel_2"), target, None)
            else {
                panic!("expected a refusal");
            };
            assert!(reason.contains("secrets"), "{reason}");
            assert!(reason.contains("run your cloud setup"), "{reason}");
        }
    }

    #[test]
    fn a_management_grant_change_without_a_base_cloud_is_a_chart_upgrade() {
        // The chart renders nothing from the management profile and no cloud identity holds it
        // when there is no base cloud, so changing it needs no cloud setup.
        let without = baseline();
        let with = with_management_grant(&without);
        for (installed, target) in [(&without, &with), (&with, &without)] {
            let decision = decide(
                &deployment(installed.clone()),
                &report("rel_2"),
                target,
                None,
            );
            assert!(
                matches!(decision, ReportDecision::Mint(_)),
                "expected a mint, got {decision:?}"
            );
        }
    }

    #[test]
    fn a_management_grant_change_on_a_base_cloud_still_needs_the_cloud_setup() {
        let without = baseline();
        let with = with_management_grant(&without);
        for (installed, target) in [(&without, &with), (&with, &without)] {
            let mut on_cloud = deployment(installed.clone());
            on_cloud.base_platform = Some(Platform::Aws);
            let ReportDecision::Refuse(reason) = decide(&on_cloud, &report("rel_2"), target, None)
            else {
                panic!("expected a refusal");
            };
            assert!(reason.contains("management identity"), "{reason}");
        }
    }

    #[test]
    fn a_service_account_on_a_base_cloud_is_refused_because_it_needs_a_cloud_identity() {
        let installed = baseline();
        let target = with_service_account(&installed);
        let mut on_cloud = deployment(installed);
        on_cloud.base_platform = Some(Platform::Aws);
        let ReportDecision::Refuse(reason) = decide(&on_cloud, &report("rel_2"), &target, None)
        else {
            panic!("expected a refusal");
        };
        assert!(reason.contains("reader-sa"), "{reason}");
        assert!(reason.contains("run your cloud setup"), "{reason}");
    }

    #[test]
    fn a_report_in_another_setup_lane_is_refused_and_a_matching_lane_mints() {
        let installed = baseline();
        let target = with_service_account(&installed);
        let mut record = deployment(installed);
        record.setup_target = Some("cloudformation".to_string());
        record.setup_fingerprint_version = Some(1);
        assert!(matches!(
            decide(&record, &report("rel_2"), &target, None),
            ReportDecision::Refuse(_)
        ));
        record.setup_target = Some("helm".to_string());
        assert!(matches!(
            decide(&record, &report("rel_2"), &target, None),
            ReportDecision::Mint(_)
        ));
    }

    #[test]
    fn only_the_deployments_own_operator_may_report() {
        let record = deployment(baseline());
        let own = Subject {
            scope: Scope::Deployment {
                project_id: "project".to_string(),
                deployment_id: "dep_1".to_string(),
            },
            ..Subject::system()
        };
        let other = Subject {
            scope: Scope::Deployment {
                project_id: "project".to_string(),
                deployment_id: "dep_2".to_string(),
            },
            ..Subject::system()
        };
        assert!(is_operator_of(&own, &record));
        assert!(!is_operator_of(&other, &record));
        assert!(!is_operator_of(&Subject::system(), &record));
    }

    /// An idle Helm deployment syncs every few seconds: with no release
    /// waiting and nothing new in the report, the manager makes no store call
    /// for the report. The mock store has no expectations, so any call fails.
    #[tokio::test]
    async fn an_idle_setup_report_makes_no_store_calls() {
        let temp = tempfile::tempdir().expect("test directory");
        let db = std::sync::Arc::new(
            crate::stores::sqlite::SqliteDatabase::new(
                &temp.path().join("manager.db").to_string_lossy(),
            )
            .await
            .expect("database"),
        );
        let state = crate::routes::sync::tests::test_app_state(
            temp.path(),
            std::sync::Arc::new(crate::traits::deployment_store::MockDeploymentStore::new()),
            std::sync::Arc::new(crate::stores::sqlite::SqliteReleaseStore::new(db.clone())),
            std::sync::Arc::new(
                crate::providers::local_credentials::LocalCredentialResolver::new(
                    temp.path().to_path_buf(),
                ),
            ),
            db,
        )
        .await;
        let subject = Subject {
            scope: Scope::Deployment {
                project_id: "project".to_string(),
                deployment_id: "dep_idle".to_string(),
            },
            ..Subject::system()
        };
        let mut record = deployment(baseline());
        record.id = "dep_idle".to_string();
        record.desired_release_id = None;
        record.runtime_metadata = Some(alien_core::RuntimeMetadata {
            installed_helm_release: Some(alien_core::InstalledHelmRelease {
                name: "acme".to_string(),
                namespace: "apps".to_string(),
            }),
            ..Default::default()
        });
        let report = alien_core::sync::InstalledSetup {
            release_id: "rel_unknown".to_string(),
            setup_target: "helm".to_string(),
            setup_fingerprint: "fp".to_string(),
            setup_fingerprint_version: 1,
            release_name: Some("acme".to_string()),
            namespace: Some("apps".to_string()),
        };
        let wrote = handle_installed_setup(&state, &subject, &record, &report).await;
        assert!(!wrote);
    }

    struct Fixture {
        state: AppState,
        subject: Subject,
        record: DeploymentRecord,
        installed_release: String,
        waiting_release: String,
        written: std::sync::Arc<std::sync::Mutex<Vec<alien_core::RuntimeMetadata>>>,
        /// The lane each write would store on the deployment.
        stored_setup: std::sync::Arc<std::sync::Mutex<Vec<Option<SetupLane>>>>,
        db: std::sync::Arc<crate::stores::sqlite::SqliteDatabase>,
        _temp: tempfile::TempDir,
    }

    /// A deployment on release R1 whose prepared stack matches R1, waiting for
    /// a release that adds a cloud resource. The store records every metadata
    /// write and then fails, so a test sees exactly what would be written.
    async fn waiting_fixture() -> Fixture {
        waiting_fixture_with(false).await
    }

    async fn waiting_fixture_with(conflict: bool) -> Fixture {
        use crate::traits::{CreateReleaseParams, ReleaseStore};
        use std::sync::{Arc, Mutex};

        let temp = tempfile::tempdir().expect("test directory");
        let db = Arc::new(
            crate::stores::sqlite::SqliteDatabase::new(
                &temp.path().join("manager.db").to_string_lossy(),
            )
            .await
            .expect("database"),
        );
        let releases = Arc::new(crate::stores::sqlite::SqliteReleaseStore::new(db.clone()));
        let publish = |stack: Stack| {
            let releases = releases.clone();
            async move {
                releases
                    .create_release(
                        &Subject::system(),
                        CreateReleaseParams {
                            project_id: "project".to_string(),
                            stacks: std::collections::HashMap::from([(
                                Platform::Kubernetes,
                                stack,
                            )]),
                            signed_stacks: Default::default(),
                            setup_templates: Default::default(),
                            git_commit_sha: None,
                            git_commit_ref: None,
                            git_commit_message: None,
                        },
                    )
                    .await
                    .expect("release")
                    .id
            }
        };
        let installed_release = publish(baseline()).await;
        let waiting_release = publish(with_storage(&baseline())).await;

        let mut record = deployment(baseline());
        record.desired_release_id = Some(waiting_release.clone());
        // The recorded baseline is what the installed release prepares to.
        let installed = releases
            .get_release(&Subject::system(), &installed_release)
            .await
            .expect("lookup")
            .expect("release");
        let prepared = prepare_target(
            &installed,
            &record,
            record.stack_settings.as_ref().expect("settings"),
            record.stack_state.as_ref().expect("stack state"),
        )
        .await
        .expect("prepared baseline");
        record
            .runtime_metadata
            .as_mut()
            .expect("metadata")
            .prepared_stack = Some(prepared);

        let written = Arc::new(Mutex::new(Vec::new()));
        let stored_setup = Arc::new(Mutex::new(Vec::new()));
        let mut store = crate::traits::deployment_store::MockDeploymentStore::new();
        let sink = written.clone();
        let setup_sink = stored_setup.clone();
        store
            .expect_update_imported_stack_state()
            .returning(move |_, _, params| {
                setup_sink.lock().expect("log").push(params.setup_lane);
                sink.lock().expect("log").push(params.runtime_metadata);
                Err(if conflict {
                    AlienError::new(crate::error::ErrorData::DeploymentChangedConcurrently {
                        deployment_id: "dep_1".to_string(),
                    })
                    .into_generic()
                } else {
                    crate::error::ErrorData::internal("stop").into_generic()
                })
            });
        let state = crate::routes::sync::tests::test_app_state(
            temp.path(),
            Arc::new(store),
            releases,
            Arc::new(
                crate::providers::local_credentials::LocalCredentialResolver::new(
                    temp.path().to_path_buf(),
                ),
            ),
            db.clone(),
        )
        .await;
        let subject = Subject {
            scope: Scope::Deployment {
                project_id: "project".to_string(),
                deployment_id: "dep_1".to_string(),
            },
            ..Subject::system()
        };
        Fixture {
            state,
            subject,
            record,
            installed_release,
            waiting_release,
            written,
            stored_setup,
            db,
            _temp: temp,
        }
    }

    /// A stale chart reports while the waiting release adds a cloud resource:
    /// the manager records, from the waiting release itself, that a chart
    /// upgrade cannot carry it.
    #[tokio::test]
    async fn the_waiting_release_decides_whether_a_chart_can_carry_it() {
        let f = waiting_fixture().await;
        // The installed chart still reports the old release.
        let mut stale = report(&f.installed_release);
        stale.release_name = None;
        handle_installed_setup(&f.state, &f.subject, &f.record, &stale).await;

        let written = f.written.lock().expect("log");
        assert_eq!(written.len(), 1, "one write records the verdict");
        let required = written[0]
            .cloud_setup_required
            .as_ref()
            .expect("the verdict is recorded");
        assert_eq!(required.release_id, f.waiting_release);
        assert!(required.reason.contains("archive"), "{}", required.reason);
    }

    /// A write that issues no authorization must not resend the stored lane:
    /// the stored fingerprint belongs to the installed release, and a store
    /// that checks a sent lane against the waiting release would refuse it
    /// on every sync. The write leaves the lane out, which keeps it.
    #[tokio::test]
    async fn a_write_without_an_authorization_keeps_the_stored_lane() {
        let mut f = waiting_fixture().await;
        f.record.setup_target = Some("helm".to_string());
        f.record.setup_fingerprint = Some("fp_installed".to_string());
        f.record.setup_fingerprint_version = Some(1);
        let mut stale = report(&f.installed_release);
        stale.release_name = None;
        handle_installed_setup(&f.state, &f.subject, &f.record, &stale).await;

        assert_eq!(f.written.lock().expect("log").len(), 1);
        assert_eq!(
            f.stored_setup.lock().expect("log")[0],
            None,
            "the stored lane is kept by sending none"
        );
    }

    /// After `helm rollback` to a chart with another setup, nothing waits: the
    /// refusal is stored for the owner instead of the report being ignored.
    #[tokio::test]
    async fn a_rollback_across_a_setup_change_is_stored_as_a_refusal() {
        let mut f = waiting_fixture().await;
        f.record.desired_release_id = None;
        f.record.status = "running".to_string();
        f.record.current_release_id = Some(f.installed_release.clone());
        // The Operator runs a chart whose setup differs from the current release's.
        let mut rolled_back = report(&f.waiting_release);
        rolled_back.release_name = None;
        handle_installed_setup(&f.state, &f.subject, &f.record, &rolled_back).await;

        let written = f.written.lock().expect("log");
        assert_eq!(written.len(), 1);
        let refusal = written[0]
            .setup_report_refusal
            .as_ref()
            .expect("the refusal is recorded");
        assert_eq!(refusal.reported_release_id, f.waiting_release);
        assert!(
            refusal.reason.contains(&f.installed_release),
            "{}",
            refusal.reason
        );
        drop(written);

        // The next sync sees the record that write produced, on a deployment
        // whose lane was not known before. The refused chart records no lane,
        // so the report is judged again and the refusal stays.
        assert_eq!(f.stored_setup.lock().expect("log")[0], None);
        f.record.runtime_metadata = Some(f.written.lock().expect("log")[0].clone());
        handle_installed_setup(&f.state, &f.subject, &f.record, &rolled_back).await;
        let written = f.written.lock().expect("log");
        assert!(
            written.iter().all(|m| m.setup_report_refusal.is_some()),
            "a later sync must not clear the refusal"
        );
    }

    /// A first install that failed setup still reports its installed setup: the
    /// manager records the verdict and the rollback refusal as it does for a
    /// running deployment, and may repair setup from this state.
    #[tokio::test]
    async fn a_report_is_accepted_while_the_first_install_has_failed_setup() {
        let mut f = waiting_fixture().await;
        f.record.status = "initial-setup-failed".to_string();
        assert!(crate::routes::stack::can_reconcile_after_import(&f.record));
        let mut stale = report(&f.installed_release);
        stale.release_name = None;
        handle_installed_setup(&f.state, &f.subject, &f.record, &stale).await;
        {
            let written = f.written.lock().expect("log");
            assert_eq!(written.len(), 1, "the report is recorded");
            assert!(written[0].cloud_setup_required.is_some());
        }
        f.record.desired_release_id = None;
        f.record.current_release_id = Some(f.installed_release.clone());
        let mut rolled_back = report(&f.waiting_release);
        rolled_back.release_name = None;
        handle_installed_setup(&f.state, &f.subject, &f.record, &rolled_back).await;
        let written = f.written.lock().expect("log");
        assert_eq!(written.len(), 2);
        assert!(written[1].setup_report_refusal.is_some());
    }

    /// The verdict is recorded; the installed chart keeps reporting what runs.
    /// Every later sync leaves the record alone: no write, no cleared verdict.
    #[tokio::test]
    async fn a_recorded_verdict_stays_while_the_release_still_waits() {
        let mut f = waiting_fixture().await;
        f.record
            .runtime_metadata
            .as_mut()
            .expect("metadata")
            .cloud_setup_required = Some(alien_core::CloudSetupRequired {
            release_id: f.waiting_release.clone(),
            reason: "This release adds or changes 'archive', which lives in your cloud account"
                .to_string(),
        });
        let mut installed = report(&f.installed_release);
        installed.release_name = None;
        for _ in 0..2 {
            let wrote = handle_installed_setup(&f.state, &f.subject, &f.record, &installed).await;
            assert!(!wrote);
        }
        assert!(
            f.written.lock().expect("log").is_empty(),
            "a settled verdict is not written again"
        );
    }

    /// The waiting release is gone: the verdict recorded for it no longer
    /// applies and is cleared.
    #[tokio::test]
    async fn a_verdict_for_a_release_that_cannot_be_prepared_is_cleared() {
        let mut f = waiting_fixture().await;
        let metadata = f.record.runtime_metadata.as_mut().expect("metadata");
        metadata.cloud_setup_required = Some(alien_core::CloudSetupRequired {
            release_id: "rel_gone".to_string(),
            reason: "stale".to_string(),
        });
        f.record.desired_release_id = Some("rel_gone".to_string());
        let mut installed = report(&f.installed_release);
        installed.release_name = None;
        handle_installed_setup(&f.state, &f.subject, &f.record, &installed).await;

        let written = f.written.lock().expect("log");
        assert_eq!(written.len(), 1);
        assert!(written[0].cloud_setup_required.is_none());
    }

    /// Reading the waiting release fails (a store error, not a missing
    /// release): that says nothing about the release, so the stored verdict
    /// stays and nothing is written. The next sync repeats the report.
    #[tokio::test]
    async fn a_store_error_reading_the_waiting_release_keeps_the_verdict() {
        let mut f = waiting_fixture().await;
        f.record
            .runtime_metadata
            .as_mut()
            .expect("metadata")
            .cloud_setup_required = Some(alien_core::CloudSetupRequired {
            release_id: f.waiting_release.clone(),
            reason: "kept".to_string(),
        });
        f.db.execute("ALTER TABLE releases RENAME TO releases_unavailable")
            .await
            .expect("break the release table");
        let mut installed = report(&f.installed_release);
        installed.release_name = None;
        let result = apply_report(&f.state, &f.subject, &f.record, &installed).await;
        assert!(result.is_err(), "the store error surfaces: {result:?}");
        assert!(
            f.written.lock().expect("log").is_empty(),
            "a store error writes nothing, so the verdict stays"
        );
    }

    /// A write that loses to a concurrent change wrote nothing, but the record
    /// is no longer the one the sync read. The caller must re-read it, or it
    /// would copy the stale metadata (including a grant a concurrent writer
    /// just stored) into the Operator's state report.
    #[tokio::test]
    async fn a_write_that_loses_a_race_tells_the_caller_to_reread() {
        let f = waiting_fixture_with(true).await;
        let mut stale = report(&f.installed_release);
        stale.release_name = None;
        let changed = handle_installed_setup(&f.state, &f.subject, &f.record, &stale).await;
        assert_eq!(
            f.written.lock().expect("log").len(),
            1,
            "the write was attempted"
        );
        assert!(changed, "the stored record moved, so it must be re-read");
    }

    /// Fetches one path from the manager's chart registry, as Helm does.
    async fn pull_chart_path(state: &AppState, path: &str) -> Vec<u8> {
        let response = charts::serve(state, &Subject::system(), &Method::GET, path).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("chart response body")
            .to_vec();
        assert!(
            status.is_success(),
            "GET {path}: {status} {}",
            String::from_utf8_lossy(&body)
        );
        body
    }

    /// The chart archive this manager serves for `release_id`, pulled over the
    /// registry routes as Helm does.
    async fn served_chart_archive(
        state: &AppState,
        chart_name: &str,
        release_id: &str,
        directory: &std::path::Path,
    ) -> std::path::PathBuf {
        let tags: serde_json::Value = serde_json::from_slice(
            &pull_chart_path(state, &format!("charts/{chart_name}/tags/list")).await,
        )
        .expect("tag list");
        let mut chart = None;
        for tag in tags["tags"].as_array().expect("tags") {
            let tag = tag.as_str().expect("tag");
            let manifest: serde_json::Value = serde_json::from_slice(
                &pull_chart_path(state, &format!("charts/{chart_name}/manifests/{tag}")).await,
            )
            .expect("manifest");
            if manifest["annotations"]["org.opencontainers.image.revision"] == release_id {
                let digest = manifest["layers"][0]["digest"].as_str().expect("layer");
                chart = Some(
                    pull_chart_path(state, &format!("charts/{chart_name}/blobs/{digest}")).await,
                );
            }
        }
        let chart = chart.unwrap_or_else(|| panic!("no chart is served for {release_id}"));
        let archive = directory.join(format!("{release_id}.tgz"));
        std::fs::write(&archive, chart).expect("write chart");
        archive
    }

    /// What the Operator installed from the chart this manager serves for
    /// `release_id` would report: the chart is rendered with `helm template`
    /// and the report is read the way the Operator reads it.
    async fn report_from_served_chart(
        state: &AppState,
        chart_name: &str,
        release_id: &str,
    ) -> InstalledSetup {
        let directory = tempfile::tempdir().expect("chart directory");
        let archive = served_chart_archive(state, chart_name, release_id, directory.path()).await;
        let output = std::process::Command::new("helm")
            .arg("template")
            .arg("shop")
            .arg(&archive)
            .args(["--namespace", "apps"])
            .args(["--set", "management.token=ax_dg_example"])
            .args([
                "--set",
                "runtime.encryption.key=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            ])
            .output()
            .expect("run helm template (helm must be installed)");
        let rendered = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "helm template failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        report_from_manifests(&rendered, release_id)
    }

    /// The report the Operator makes from manifests: `- name: X` followed by
    /// `value: "..."` for env entries; the ConfigMap holds the release in
    /// `setup-release-id`. Works on `helm template` and `kubectl get -o yaml`.
    fn report_from_manifests(rendered: &str, release_id: &str) -> InstalledSetup {
        let unquote = |value: &str| value.trim().trim_matches('"').to_string();
        let mut env = BTreeMap::new();
        let mut release_file = None;
        let mut lines = rendered.lines().map(str::trim).peekable();
        while let Some(line) = lines.next() {
            if let Some(name) = line.strip_prefix("- name: ") {
                if let Some(value) = lines.peek().and_then(|next| next.strip_prefix("value: ")) {
                    env.insert(name.to_string(), unquote(value));
                }
            } else if let Some(value) = line.strip_prefix("setup-release-id: ") {
                release_file = Some(unquote(value));
            }
        }
        let setup_env = |name: &str| {
            env.get(name).cloned().unwrap_or_else(|| {
                panic!(
                    "the chart served for release {release_id} gives the Operator no {name}, so the installed setup is never reported; Operator env: {:?}",
                    env.keys().collect::<Vec<_>>()
                )
            })
        };
        let setup_target = setup_env("OPERATOR_SETUP_TARGET");
        let setup_fingerprint = setup_env("OPERATOR_SETUP_FINGERPRINT");
        InstalledSetup {
            release_id: release_file.unwrap_or_else(|| {
                panic!("the chart served for release {release_id} records no setup release")
            }),
            setup_target,
            setup_fingerprint,
            setup_fingerprint_version: setup_env("OPERATOR_SETUP_FINGERPRINT_VERSION")
                .parse()
                .expect("fingerprint version"),
            release_name: Some(setup_env("OPERATOR_HELM_RELEASE")),
            namespace: Some(setup_env("KUBERNETES_NAMESPACE")),
        }
    }

    /// The deployment as the SQLite store returns it.
    async fn stored(deployments: &SqliteDeploymentStore, id: &str) -> DeploymentRecord {
        deployments
            .get_deployment(&Subject::system(), id)
            .await
            .expect("read deployment")
            .expect("deployment exists")
    }

    /// A manager with two published releases and one Helm-installed deployment
    /// (no setup lane yet) in the SQLite store. The deployment's prepared
    /// stack is `first`'s when `on_second` is false, else `second`'s; it waits
    /// for `second` when `waits_for_second` is set.
    struct World {
        state: AppState,
        deployments: Arc<SqliteDeploymentStore>,
        operator: Subject,
        deployment_id: String,
        first: String,
        second: String,
        _temp: tempfile::TempDir,
    }

    async fn store_world(
        first: Stack,
        second: Stack,
        status: &str,
        on_second: bool,
        waits_for_second: bool,
    ) -> World {
        let temp = tempfile::tempdir().expect("test directory");
        let db = Arc::new(
            SqliteDatabase::new(&temp.path().join("manager.db").to_string_lossy())
                .await
                .expect("database"),
        );
        let releases = Arc::new(SqliteReleaseStore::new(db.clone()));
        let deployments = Arc::new(SqliteDeploymentStore::new(db.clone()));
        let publish = |stack: Stack| {
            let releases = releases.clone();
            async move {
                releases
                    .create_release(
                        &Subject::system(),
                        CreateReleaseParams {
                            project_id: "default".to_string(),
                            stacks: std::collections::HashMap::from([(
                                Platform::Kubernetes,
                                stack,
                            )]),
                            git_commit_sha: None,
                            git_commit_ref: None,
                            git_commit_message: None,
                            setup_templates: Default::default(),
                            signed_stacks: Default::default(),
                        },
                    )
                    .await
                    .expect("release")
            }
        };
        let first = publish(first).await;
        let second = publish(second).await;
        let group = deployments
            .create_deployment_group(
                &Subject::system(),
                CreateDeploymentGroupParams {
                    name: "customers".to_string(),
                    max_deployments: 10,
                    setup: Default::default(),
                },
            )
            .await
            .expect("deployment group");
        let template = deployment(baseline());
        let installed = if on_second { &second } else { &first };
        let prepared = prepare_target(
            installed,
            &template,
            template.stack_settings.as_ref().expect("settings"),
            template.stack_state.as_ref().expect("stack state"),
        )
        .await
        .expect("prepared installed release");
        let created = deployments
            .create_with_state(
                &Subject::system(),
                CreateImportedDeploymentParams {
                    deployment_protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                    name: template.name.clone(),
                    deployment_group_id: group.id,
                    platform: Platform::Kubernetes,
                    base_platform: None,
                    stack_settings: Default::default(),
                    stack_state: StackState::new(Platform::Kubernetes),
                    environment_info: None,
                    runtime_metadata: RuntimeMetadata {
                        prepared_stack: Some(prepared),
                        ..RuntimeMetadata::default()
                    },
                    status: status.to_string(),
                    current_release_id: Some(installed.id.clone()),
                    desired_release_id: waits_for_second.then(|| second.id.clone()),
                    import_source: None,
                    setup_metadata: None,
                    setup_target: String::new(),
                    setup_fingerprint: String::new(),
                    setup_fingerprint_version: 0,
                    deployment_token: None,
                    management_config: None,
                    input_values: Default::default(),
                },
            )
            .await
            .expect("deployment");
        // A Helm install registers without a setup lane; its first report
        // records one.
        db.execute(
            "UPDATE deployments SET setup_target = NULL, setup_fingerprint = NULL, setup_fingerprint_version = NULL",
        )
        .await
        .expect("clear the setup lane");
        let mut state = crate::routes::sync::tests::test_app_state(
            temp.path(),
            deployments.clone(),
            releases.clone(),
            Arc::new(
                crate::providers::local_credentials::LocalCredentialResolver::new(
                    temp.path().to_path_buf(),
                ),
            ),
            db.clone(),
        )
        .await;
        state.charts = Some(Arc::new(ChartSettings::new(
            Some("alien-operator:test".to_string()),
            false,
        )));
        let operator = Subject {
            scope: Scope::Deployment {
                project_id: created.project_id.clone(),
                deployment_id: created.id.clone(),
            },
            ..Subject::system()
        };
        World {
            state,
            deployments,
            operator,
            deployment_id: created.id,
            first: first.id,
            second: second.id,
            _temp: temp,
        }
    }

    impl World {
        async fn sync(&self, report: &InstalledSetup) -> DeploymentRecord {
            handle_installed_setup(
                &self.state,
                &self.operator,
                &stored(&self.deployments, &self.deployment_id).await,
                report,
            )
            .await;
            stored(&self.deployments, &self.deployment_id).await
        }
    }

    /// `helm rollback` to the chart for release 1 while the deployment runs
    /// release 3, which adds a service account. Nothing waits. The charts are
    /// pulled from the manager and rendered with helm, the deployment is
    /// stored in SQLite, and two syncs report the rolled-back chart: the
    /// refusal naming the current release's chart is stored and survives.
    #[tokio::test]
    async fn a_helm_rollback_across_a_setup_change_stays_refused_in_the_store() {
        let world = store_world(
            baseline(),
            with_service_account(&baseline()),
            "running",
            true,
            false,
        )
        .await;
        let rolled_back = report_from_served_chart(&world.state, "app", &world.first).await;
        let current_chart = report_from_served_chart(&world.state, "app", &world.second).await;
        assert_ne!(
            rolled_back.setup_fingerprint,
            current_chart.setup_fingerprint
        );
        assert_rollback_stays_refused(&world, &rolled_back).await;
    }

    async fn assert_rollback_stays_refused(world: &World, rolled_back: &InstalledSetup) {
        for sync in 1..=2 {
            let record = world.sync(rolled_back).await;
            assert_eq!(record.status, "running");
            let refusal = record
                .runtime_metadata
                .expect("metadata")
                .setup_report_refusal
                .unwrap_or_else(|| panic!("sync {sync}: the rollback must stay refused"));
            assert_eq!(refusal.reported_release_id, world.first);
            assert!(refusal.reason.contains(&world.second), "{}", refusal.reason);
        }
    }

    /// A Helm deployment that has no setup lane yet waits for a release, and
    /// its Operator reports a chart for a release this manager cannot read.
    /// The refusal is stored, and since the chart is refused and the lane is
    /// unknown, no lane is recorded: the stored lane stays empty.
    #[tokio::test]
    async fn a_refused_chart_on_a_deployment_with_no_setup_lane_is_stored_without_a_lane() {
        let world = store_world(baseline(), with_vault(&baseline()), "updating", false, true).await;
        let before = stored(&world.deployments, &world.deployment_id).await;
        assert_eq!(before.setup_target, None);
        assert_eq!(
            before.desired_release_id.as_deref(),
            Some(world.second.as_str())
        );

        let mut unknown = report("rel_unknown");
        unknown.setup_target = "helm".to_string();
        let record = world.sync(&unknown).await;

        let refusal = record
            .runtime_metadata
            .as_ref()
            .expect("metadata")
            .setup_report_refusal
            .as_ref()
            .expect("the refusal is stored");
        assert_eq!(refusal.reported_release_id, "rel_unknown");
        assert!(
            refusal.reason.contains("Release rel_unknown is unknown"),
            "{}",
            refusal.reason
        );
        assert_eq!(
            (
                record.setup_target.as_deref(),
                record.setup_fingerprint.as_deref(),
                record.setup_fingerprint_version,
            ),
            (None, None, None),
            "a refused chart on a deployment with no lane records no lane"
        );
        assert_eq!(record.status, "updating");
    }

    fn helm(args: &[&str]) -> String {
        let output = std::process::Command::new("helm")
            .args(args)
            .output()
            .expect("run helm");
        assert!(
            output.status.success(),
            "helm {args:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// What the Operator would report from the chart installed in the cluster:
    /// the Deployment's environment and the setup ConfigMap, read with kubectl.
    fn report_from_cluster(namespace: &str, release_id: &str) -> InstalledSetup {
        let output = std::process::Command::new("kubectl")
            .args([
                "-n",
                namespace,
                "get",
                "deployments,configmaps",
                "-o",
                "yaml",
            ])
            .output()
            .expect("run kubectl");
        assert!(output.status.success(), "kubectl get failed");
        report_from_manifests(&String::from_utf8_lossy(&output.stdout), release_id)
    }

    const KIND_INSTALL_ARGS: [&str; 4] = [
        "--set",
        "management.token=ax_dg_example",
        "--set",
        "runtime.encryption.key=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    ];

    /// Real `helm install`, `helm upgrade` and `helm rollback` on a Kind
    /// cluster with the charts this manager serves. The rolled-back chart's
    /// setup is read from the cluster, and the manager keeps the deployment
    /// running with the refusal stored. Run with `kubectl` pointed at a
    /// disposable cluster:
    /// `cargo test -p alien-manager --lib kind_ -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs a disposable Kind cluster, helm and kubectl"]
    async fn kind_a_real_helm_rollback_across_a_setup_change_is_refused() {
        const NAMESPACE: &str = "alien-setup-rollback";
        const RELEASE: &str = "shop";
        let world = store_world(
            baseline(),
            with_service_account(&baseline()),
            "running",
            true,
            false,
        )
        .await;
        let charts = tempfile::tempdir().expect("chart directory");
        let r1 = served_chart_archive(&world.state, "app", &world.first, charts.path()).await;
        let r3 = served_chart_archive(&world.state, "app", &world.second, charts.path()).await;
        let (r1, r3) = (
            r1.to_string_lossy().into_owned(),
            r3.to_string_lossy().into_owned(),
        );
        let _ = helm(&["uninstall", RELEASE, "-n", NAMESPACE, "--ignore-not-found"]);
        let mut install = vec![
            "install",
            RELEASE,
            r1.as_str(),
            "-n",
            NAMESPACE,
            "--create-namespace",
        ];
        install.extend(KIND_INSTALL_ARGS);
        helm(&install);
        let mut upgrade = vec!["upgrade", RELEASE, r3.as_str(), "-n", NAMESPACE];
        upgrade.extend(KIND_INSTALL_ARGS);
        helm(&upgrade);
        let upgraded = report_from_cluster(NAMESPACE, &world.second);
        println!("after helm upgrade the cluster reports {upgraded:?}");
        assert_eq!(upgraded.release_id, world.second);

        helm(&["rollback", RELEASE, "1", "-n", NAMESPACE]);
        let rolled_back = report_from_cluster(NAMESPACE, &world.first);
        println!("after helm rollback the cluster reports {rolled_back:?}");
        assert_eq!(rolled_back.release_id, world.first);
        assert_ne!(rolled_back.setup_fingerprint, upgraded.setup_fingerprint);
        assert_rollback_stays_refused(&world, &rolled_back).await;
        let record = stored(&world.deployments, &world.deployment_id).await;
        println!(
            "the manager keeps status {} and stores {:?}",
            record.status,
            record.runtime_metadata.and_then(|m| m.setup_report_refusal)
        );
        let _ = helm(&["uninstall", RELEASE, "-n", NAMESPACE, "--ignore-not-found"]);
    }

    /// A first install whose release 1 includes a frozen service account fails
    /// setup; release 2 drops it and is pinned. Pin and retry cannot change the
    /// installed chart's setup, so the way out is `helm upgrade` to release 2's
    /// chart, whose report the manager must accept in initial-setup-failed.
    /// Real helm install and upgrade on a Kind cluster.
    #[tokio::test]
    #[ignore = "needs a disposable Kind cluster, helm and kubectl"]
    async fn kind_helm_upgrade_moves_a_failed_first_install_to_the_pinned_release() {
        const NAMESPACE: &str = "alien-setup-first-install";
        const RELEASE: &str = "shop";
        let world = store_world(
            with_service_account(&baseline()),
            baseline(),
            "initial-setup-failed",
            false,
            true,
        )
        .await;
        let charts = tempfile::tempdir().expect("chart directory");
        let r1 = served_chart_archive(&world.state, "app", &world.first, charts.path()).await;
        let r2 = served_chart_archive(&world.state, "app", &world.second, charts.path()).await;
        let (r1, r2) = (
            r1.to_string_lossy().into_owned(),
            r2.to_string_lossy().into_owned(),
        );
        let _ = helm(&["uninstall", RELEASE, "-n", NAMESPACE, "--ignore-not-found"]);
        let mut install = vec![
            "install",
            RELEASE,
            r1.as_str(),
            "-n",
            NAMESPACE,
            "--create-namespace",
        ];
        install.extend(KIND_INSTALL_ARGS);
        helm(&install);
        let installed = report_from_cluster(NAMESPACE, &world.first);
        println!("release 1's chart reports {installed:?}");
        let record = world.sync(&installed).await;
        println!("status after release 1's report: {}", record.status);

        let mut upgrade = vec!["upgrade", RELEASE, r2.as_str(), "-n", NAMESPACE];
        upgrade.extend(KIND_INSTALL_ARGS);
        helm(&upgrade);
        let upgraded = report_from_cluster(NAMESPACE, &world.second);
        println!("release 2's chart reports {upgraded:?}");
        assert_eq!(upgraded.release_id, world.second);
        let record = world.sync(&upgraded).await;
        let metadata = record.runtime_metadata.expect("metadata");
        println!(
            "status {}; authorization {:?}; refusal {:?}",
            record.status, metadata.setup_update_authorization, metadata.setup_report_refusal
        );
        let authorization = metadata
            .setup_update_authorization
            .expect("the upgrade to the pinned release's chart is accepted");
        assert_eq!(authorization.release_id, world.second);
        assert!(metadata.setup_report_refusal.is_none());
        let _ = helm(&["uninstall", RELEASE, "-n", NAMESPACE, "--ignore-not-found"]);
    }

    /// A Helm install of the standalone manager's own chart, paused on a
    /// release that adds a frozen service account. Upgrading to the chart the
    /// manager serves for that release completes the update; the chart for the
    /// installed release does not. Everything goes through the SQLite store.
    #[tokio::test]
    async fn the_chart_this_manager_serves_completes_a_setup_update() {
        let temp = tempfile::tempdir().expect("test directory");
        let db = Arc::new(
            SqliteDatabase::new(&temp.path().join("manager.db").to_string_lossy())
                .await
                .expect("database"),
        );
        let releases = Arc::new(SqliteReleaseStore::new(db.clone()));
        let deployments = Arc::new(SqliteDeploymentStore::new(db.clone()));
        let publish = |stack: Stack| {
            let releases = releases.clone();
            async move {
                releases
                    .create_release(
                        &Subject::system(),
                        CreateReleaseParams {
                            project_id: "default".to_string(),
                            stacks: std::collections::HashMap::from([(
                                Platform::Kubernetes,
                                stack,
                            )]),
                            signed_stacks: Default::default(),
                            setup_templates: Default::default(),
                            git_commit_sha: None,
                            git_commit_ref: None,
                            git_commit_message: None,
                        },
                    )
                    .await
                    .expect("release")
            }
        };
        let installed = publish(baseline()).await;
        let waiting = publish(with_service_account(&baseline())).await;

        let group = deployments
            .create_deployment_group(
                &Subject::system(),
                CreateDeploymentGroupParams {
                    name: "customers".to_string(),
                    max_deployments: 10,
                    setup: Default::default(),
                },
            )
            .await
            .expect("deployment group");
        let template = deployment(baseline());
        let prepared = prepare_target(
            &installed,
            &template,
            template.stack_settings.as_ref().expect("settings"),
            template.stack_state.as_ref().expect("stack state"),
        )
        .await
        .expect("prepared baseline");
        let created = deployments
            .create_with_state(
                &Subject::system(),
                CreateImportedDeploymentParams {
                    deployment_protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                    name: template.name.clone(),
                    deployment_group_id: group.id,
                    platform: Platform::Kubernetes,
                    base_platform: None,
                    stack_settings: Default::default(),
                    stack_state: StackState::new(Platform::Kubernetes),
                    environment_info: None,
                    runtime_metadata: RuntimeMetadata {
                        prepared_stack: Some(prepared.clone()),
                        ..RuntimeMetadata::default()
                    },
                    status: "update-failed".to_string(),
                    current_release_id: Some(installed.id.clone()),
                    desired_release_id: Some(waiting.id.clone()),
                    import_source: None,
                    setup_metadata: None,
                    setup_target: String::new(),
                    setup_fingerprint: String::new(),
                    setup_fingerprint_version: 0,
                    deployment_token: None,
                    management_config: None,
                    input_values: Default::default(),
                },
            )
            .await
            .expect("deployment");
        // A Helm install registers without a setup lane; its first report
        // records one.
        db.execute(
            "UPDATE deployments SET setup_target = NULL, setup_fingerprint = NULL, setup_fingerprint_version = NULL",
        )
        .await
        .expect("clear the setup lane");

        let mut state = crate::routes::sync::tests::test_app_state(
            temp.path(),
            deployments.clone(),
            releases.clone(),
            Arc::new(
                crate::providers::local_credentials::LocalCredentialResolver::new(
                    temp.path().to_path_buf(),
                ),
            ),
            db.clone(),
        )
        .await;
        state.charts = Some(Arc::new(ChartSettings::new(
            Some("alien-operator:test".to_string()),
            false,
        )));
        let operator = Subject {
            scope: Scope::Deployment {
                project_id: created.project_id.clone(),
                deployment_id: created.id.clone(),
            },
            ..Subject::system()
        };

        // Before the upgrade the installed chart reports the installed
        // release: nothing is authorized and the update stays paused.
        let before = report_from_served_chart(&state, "app", &installed.id).await;
        assert_eq!(before.release_id, installed.id);
        assert_eq!(before.setup_target, "kubernetes");
        assert_eq!(before.release_name.as_deref(), Some("shop"));
        assert_eq!(before.namespace.as_deref(), Some("apps"));
        handle_installed_setup(
            &state,
            &operator,
            &stored(&deployments, &created.id).await,
            &before,
        )
        .await;
        let record = stored(&deployments, &created.id).await;
        assert_eq!(record.status, "update-failed");
        let metadata = record.runtime_metadata.expect("metadata");
        assert!(metadata.setup_update_authorization.is_none());
        assert_eq!(
            metadata.installed_helm_release,
            Some(alien_core::InstalledHelmRelease {
                name: "shop".to_string(),
                namespace: "apps".to_string(),
            })
        );
        assert_eq!(record.setup_target.as_deref(), Some("kubernetes"));
        assert_eq!(
            record.setup_fingerprint_version,
            Some(before.setup_fingerprint_version)
        );

        // `helm upgrade` to the chart for the waiting release: a different
        // setup, so the Operator restarts and reports it, and the manager
        // authorizes exactly this change.
        let after = report_from_served_chart(&state, "app", &waiting.id).await;
        assert_eq!(after.release_id, waiting.id);
        assert_ne!(
            after.setup_fingerprint, before.setup_fingerprint,
            "a chart with a different setup must restart the Operator"
        );
        handle_installed_setup(
            &state,
            &operator,
            &stored(&deployments, &created.id).await,
            &after,
        )
        .await;
        let record = stored(&deployments, &created.id).await;
        assert_eq!(record.status, "update-pending");
        assert_eq!(
            record.setup_fingerprint.as_deref(),
            Some(after.setup_fingerprint.as_str())
        );
        let authorization = record
            .runtime_metadata
            .expect("metadata")
            .setup_update_authorization
            .expect("the upgrade authorizes the setup update");
        assert_eq!(authorization.release_id, waiting.id);
        assert_eq!(authorization.setup_fingerprint, after.setup_fingerprint);
        assert_eq!(authorization.setup_target, "kubernetes");
        assert_eq!(
            authorization.baseline_frozen_digest,
            prepared.setup_update_digest()
        );

        // A newer release adds a cloud resource. The stored verdict and the
        // refusal of the now-stale chart survive the SQLite round trip.
        let cloud = publish(with_storage(&with_service_account(&baseline()))).await;
        deployments
            .set_deployment_desired_release(&Subject::system(), &created.id, &cloud.id)
            .await
            .expect("point at the cloud release");
        handle_installed_setup(
            &state,
            &operator,
            &stored(&deployments, &created.id).await,
            &after,
        )
        .await;
        let required = stored(&deployments, &created.id)
            .await
            .runtime_metadata
            .expect("metadata")
            .cloud_setup_required
            .expect("the cloud setup verdict is stored");
        assert_eq!(required.release_id, cloud.id);
        handle_installed_setup(
            &state,
            &operator,
            &stored(&deployments, &created.id).await,
            &after,
        )
        .await;
        let refusal = stored(&deployments, &created.id)
            .await
            .runtime_metadata
            .expect("metadata")
            .setup_report_refusal
            .expect("the stale chart's refusal is stored");
        assert_eq!(refusal.reported_release_id, waiting.id);
        assert!(refusal.reason.contains(&cloud.id), "{}", refusal.reason);

        // A release that changes only Live code keeps the chart's setup: the
        // Operator's pod template, and so the running Operator, stays as it is.
        let live_code = |image: &str| {
            Stack::new("live-code".to_string())
                .permission("runtime", alien_core::permissions::PermissionProfile::new())
                .add(
                    ServiceAccount::new("execution-sa".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .add(
                    alien_core::Worker::new("api".to_string())
                        .code(alien_core::WorkerCode::Image {
                            image: image.to_string(),
                        })
                        .permissions("runtime".to_string())
                        .build(),
                    ResourceLifecycle::Live,
                )
                .build()
        };
        let first = publish(live_code("example.com/api:1")).await;
        let second = publish(live_code("example.com/api:2")).await;
        let first = report_from_served_chart(&state, "live-code", &first.id).await;
        let second = report_from_served_chart(&state, "live-code", &second.id).await;
        assert_ne!(first.release_id, second.release_id);
        assert_eq!(
            first.setup_fingerprint, second.setup_fingerprint,
            "a Live code change must not change the chart's setup"
        );
    }
}
