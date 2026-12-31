//! Stack import endpoint for setup artifacts.
//!
//! `POST /v1/stack/import` is the manager-side ingress for setup-driver
//! import payloads. A CloudFormation custom resource, the Terraform
//! provider's `alien_deployment` resource, or the Helm bootstrap chart sends
//! a [`StackImportRequest`] containing every resource it has just provisioned
//! along with its typed `ImportData` payload. The handler:
//!
//! 1. Authenticates the caller via the inbound deployment-group token.
//! 2. Resolves the active stack from the requested release, or the latest
//!    release when the payload omits `releaseId`.
//! 3. Dispatches each `ImportedResource` through
//!    [`alien_infra::ImporterRegistry`] to produce a typed
//!    [`StackResourceState`] form.
//! 4. Merges setup-owned state into the imported deployment's stack state. New
//!    imports with pending setup resources start at `initial-setup`; otherwise
//!    they start at `provisioning` so the manager can complete Live work.
//!
//! Naming. The caller supplies `deploymentName` for the deployment row and
//! `resourcePrefix` for physical resource names. Setup drivers may use the
//! same value, but the manager treats them as separate contracts. If a
//! deployment with that name already exists in the deployment group and was
//! also imported, the handler merges setup state. A collision
//! with a native deployment returns 409.

use std::collections::{BTreeMap, HashMap};

use axum::{
    extract::{Json, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use sha2::{Digest, Sha256};
use tracing::warn;

use alien_core::{
    container_resources::keep_volume_sizes_over_setup_source,
    import::{
        ImportContext, ImportedResource, StackImportRequest, StackImportResponse,
        MAX_SUPPORTED_SETUP_IMPORT_FORMAT_VERSION, MIN_SUPPORTED_SETUP_IMPORT_FORMAT_VERSION,
    },
    is_valid_resource_prefix, AwsEnvironmentInfo, AzureEnvironmentInfo, DeploymentConfig,
    DeploymentStatus, EnvironmentInfo, EnvironmentVariablesSnapshot, ExternalBindings,
    GcpEnvironmentInfo, KubernetesCluster, Platform, RemoteStackManagement, ResourceLifecycle,
    ResourceStatus, RuntimeMetadata, SetupUpdateAuthorization, Stack, StackResourceState,
    StackSettings, StackState, RESOURCE_PREFIX_ERROR_MESSAGE,
};
use alien_error::{AlienError, Context, IntoAlienError};
use alien_preflights::compatibility::PermissionProfilesUnchangedCheck;
use alien_preflights::mutations::{DeploymentCompute, RegisteredCompute};

use super::{auth, AppState};
use crate::auth::{verified_setup::VerifiedSetupImport, Role, Scope, Subject};
use crate::error::ErrorData;
use crate::ids;
use crate::traits::{
    compute_kept_over_setup, CreateImportedDeploymentParams, CreateTokenParams, DeploymentRecord,
    ReleaseRecord, SetupLane, TokenType, UpdateImportedDeploymentParams,
};

pub fn router() -> Router<AppState> {
    Router::new().route("/v1/stack/import", post(stack_import))
}

/// `POST /v1/stack/import` — Inbound: deployment-group bearer.
///
/// The body's `deploymentGroupToken` field is informational (mirrored back
/// for log correlation) — actual authentication is the standard `Authorization
/// Bearer` header processed by [`auth::require_auth`]. The handler tolerates
/// the body field being either the raw token or empty; it never reads
/// credentials from the body to make the secret path uniform with every
/// other endpoint.
#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/stack/import",
    tag = "stack-import",
    request_body = StackImportRequest,
    responses(
        (status = 200, description = "Imported stack updated", body = StackImportResponse),
        (status = 201, description = "Stack imported", body = StackImportResponse),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Deployment group or release not found"),
        (status = 409, description = "Deployment name conflict, or the current release cannot be read to resolve a gate answer"),
    )
))]
pub async fn stack_import(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(raw_req): Json<serde_json::Value>,
) -> Response {
    let req = match parse_stack_import_request(raw_req) {
        Ok(req) => req,
        Err(e) => return e.into_response(),
    };
    let subject = match auth::require_auth(&state, &headers).await {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    if subject.role == Role::VerifiedSetupImporter {
        return ErrorData::forbidden("Verified setup authority requires the cloud verifier")
            .into_response();
    }
    stack_import_as(state, subject, req, None).await
}

/// Local adapter entry point after authoritative cloud verification. No bearer
/// is issued or forwarded. The exact intent is pinned before import processing;
/// persistence must atomically fence its binding revision and deadline.
pub async fn stack_import_verified(
    state: AppState,
    authority: VerifiedSetupImport,
    request: StackImportRequest,
) -> Response {
    if !authority.covers_request(&request) {
        return ErrorData::forbidden("Verified setup intent is expired or does not match")
            .into_response();
    }
    let request = match serde_json::to_value(request)
        .into_alien_error()
        .context(ErrorData::BadRequest {
            reason: "Could not normalize verified setup intent".into(),
        })
        .and_then(parse_stack_import_request)
    {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    stack_import_as(state, authority.subject(), request, Some(authority)).await
}

async fn stack_import_as(
    state: AppState,
    subject: Subject,
    mut req: StackImportRequest,
    verified: Option<VerifiedSetupImport>,
) -> Response {
    // Bootstrap may create in a group. A deployment credential may only
    // re-register its own existing setup; it must never fall through to create.
    let deployment_group_id = match &subject.scope {
        Scope::DeploymentGroup {
            deployment_group_id,
            ..
        } => deployment_group_id.clone(),
        Scope::Deployment { deployment_id, .. } => {
            let existing = match state
                .deployment_store
                .get_deployment(&subject, deployment_id)
                .await
            {
                Ok(Some(deployment)) => deployment,
                Ok(None) => return ErrorData::not_found_deployment(deployment_id).into_response(),
                Err(error) => return error.into_response(),
            };
            if existing.name != req.deployment_name.trim()
                || !state.authz.can_import_setup(&subject, &existing)
            {
                return ErrorData::forbidden("Cannot register setup for another deployment")
                    .into_response();
            }
            existing.deployment_group_id.clone()
        }
        _ => {
            return ErrorData::forbidden(
                "Stack import requires a deployment-group or deployment token",
            )
            .into_response();
        }
    };

    // Validate what the request sets. For an existing deployment the stored list replaces
    // the incoming one below, so a stored list that is already invalid cannot block it.
    if let Err(message) = req.stack_settings.validate_endpoint_source_ranges() {
        return ErrorData::bad_request(message).into_response();
    }
    if let Err(e) = super::deployments::refuse_unenforced_source_ranges(
        &req.stack_settings,
        state.deployment_store.enforces_endpoint_source_ranges(),
    ) {
        return e.into_response();
    }
    let automatic = req.stack_settings.setup_management == alien_core::SetupManagement::Automatic;
    let mut approved_automatic_installation = None;
    if automatic {
        let approved = match lookup_import_deployment(
            &state,
            &subject,
            &deployment_group_id,
            req.deployment_name.trim(),
        )
        .await
        {
            Ok(Some(existing)) => {
                if existing.import_source.is_some()
                    && state.authz.can_import_setup(&subject, &existing)
                {
                    if let Err(error) = validate_reserved_setup_management(&req, &existing) {
                        return error.into_response();
                    }
                }
                let approved = matches!(
                    req.platform,
                    Platform::Aws | Platform::Gcp | Platform::Azure
                ) && existing.import_source.is_some()
                    && state.authz.can_import_setup(&subject, &existing)
                    && existing.stack_settings.as_ref().is_some_and(|settings| {
                        settings.setup_management == alien_core::SetupManagement::Automatic
                    })
                    && (existing.status == "pending"
                        || existing
                            .runtime_metadata
                            .as_ref()
                            .is_some_and(|metadata| metadata.automatic_setup));
                if approved {
                    approved_automatic_installation = Some(existing);
                }
                approved
            }
            Ok(None) => false,
            Err(error) => return error.into_response(),
        };
        if !approved {
            return ErrorData::bad_request("Ongoing management registration requires its approved own-environment installation.").into_response();
        }
    }

    if req.resources.is_empty() {
        return ErrorData::bad_request(
            "Stack import payload must include at least one imported resource",
        )
        .into_response();
    }

    let deployment_name = req.deployment_name.trim().to_string();
    if deployment_name.is_empty() {
        return ErrorData::bad_request(
            "Stack import payload must include a non-empty deploymentName",
        )
        .into_response();
    }
    let resource_prefix = req.resource_prefix.trim().to_string();
    if !is_valid_resource_prefix(&resource_prefix) {
        return ErrorData::bad_request(RESOURCE_PREFIX_ERROR_MESSAGE).into_response();
    }
    if let Err(e) = assert_supported_import_region(&state.config, &req) {
        return e.into_response();
    }
    let setup_metadata = match setup_metadata_for_persistence(&req) {
        Ok(metadata) => metadata,
        Err(error) => return error.into_response(),
    };

    let protected_channel = req
        .stack_settings
        .signing
        .as_ref()
        .map(|signing| signing.channel.clone());
    let release = if let Some(authority) = &verified {
        match state
            .release_store
            .get_verified_setup_release(authority)
            .await
        {
            Ok(Some(release)) => release,
            Ok(None) => return ErrorData::not_found_release(&authority.release_id).into_response(),
            Err(error) => return error.into_response(),
        }
    } else {
        match (req.release_id.as_deref(), protected_channel) {
            (Some(release_id), _) => {
                match state.release_store.get_release(&subject, release_id).await {
                    Ok(Some(r)) => r,
                    Ok(None) => return ErrorData::not_found_release(release_id).into_response(),
                    Err(e) => return e.into_response(),
                }
            }
            // A protected setup is signed before its release exists, so it names none: it
            // installs the release signed for its channel whose stack it was rendered from,
            // never whatever is newest.
            (None, Some(channel)) => {
                let query = crate::traits::ProtectedSetupQuery {
                    platform: req.platform,
                    channel,
                    setup_target: req.setup_target.clone(),
                    setup_fingerprint: req.setup_fingerprint.clone(),
                    setup_fingerprint_version: req.setup_fingerprint_version,
                };
                match state
                    .release_store
                    .get_release_for_protected_setup(&subject, &query)
                    .await
                {
                    Ok(Some(r)) => r,
                    Ok(None) => {
                        return alien_error::AlienError::new(
                            ErrorData::ProtectedSetupReleaseNotFound {
                                platform: query.platform,
                                channel: query.channel,
                                setup_fingerprint: query.setup_fingerprint,
                                setup_fingerprint_version: query.setup_fingerprint_version,
                            },
                        )
                        .into_response();
                    }
                    Err(e) => return e.into_response(),
                }
            }
            (None, None) => match state.release_store.get_latest_release(&subject).await {
                Ok(Some(r)) => r,
                Ok(None) => {
                    return ErrorData::bad_request(
                        "No release exists in this project — run `alien release` before \
                     importing a stack from a setup artifact",
                    )
                    .into_response();
                }
                Err(e) => return e.into_response(),
            },
        }
    };

    let source_stack = match resolve_stack(&release, req.platform) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let stack_inputs = source_stack.inputs.clone();
    // A gated resource renders behind its input in the setup template, so its
    // absence from the delivered resource ids IS the deployer's answer,
    // resolved on the declared stack before anything else runs. The answers
    // are recorded on the deployment, where the fixity check holds every
    // later value against them — starting with this request's own input
    // values, which must not contradict what the template actually created:
    // a live resource sharing a frozen gate would otherwise follow the
    // contradicting value instead of the frozen answer.
    // Deferred resources cannot answer gates by presence. Recover workspace-managed
    // non-secret inputs from the approved reservation; deployer secrets stay in cloud storage.
    if let Some(existing) = &approved_automatic_installation {
        for input in &stack_inputs {
            if input.kind != alien_core::StackInputKind::Secret {
                if let Some(value) = existing.input_values.get(&input.id) {
                    req.input_values
                        .entry(input.id.clone())
                        .or_insert_with(|| value.clone());
                }
            }
        }
    }
    let existing_deployment =
        match lookup_import_deployment(&state, &subject, &deployment_group_id, &deployment_name)
            .await
        {
            Ok(existing) => existing,
            Err(error) => return error.into_response(),
        };
    // A deployer secret lives only in the customer's own secret store; the import never carries
    // its value. Refused before the rollback branch, as on the normal path below. An input whose
    // condition is off is skipped: the normal path drops its value. Conditions are resolved as the
    // normal path resolves them: the group's answers, then this request's, with defaults.
    let secret_condition_unanswered = source_stack.inputs.iter().any(|input| {
        alien_core::is_deployer_secret_input(input)
            && input
                .when
                .as_ref()
                .is_some_and(|condition| !req.input_values.contains_key(&condition.input))
    });
    // A waiting release can have the setup from before the last update, for example one that takes
    // a pool out again. Registering it installs that release; it is not a rollback.
    let installs_waiting_release = existing_deployment
        .as_ref()
        .is_some_and(|existing| registers_waiting_release(existing, &release, &req));
    let rollback_candidate = existing_deployment.as_ref().is_some_and(|existing| {
        !installs_waiting_release
            && existing.import_source.is_some()
            && previous_setup_to_restore(existing, &req)
                .is_some_and(|previous| update_setup_was_imported(existing, previous))
    });
    let early_group_values = if !matches!(subject.scope, Scope::Deployment { .. })
        && (secret_condition_unanswered || rollback_candidate)
    {
        match state
            .deployment_store
            .get_deployment_group(&subject, &deployment_group_id)
            .await
        {
            Ok(Some(dg)) => dg.setup.input_values,
            Ok(None) => return ErrorData::not_found_group(&deployment_group_id).into_response(),
            Err(error) => return error.into_response(),
        }
    } else {
        HashMap::new()
    };
    // A gate the setup answered by leaving its resource out is answered, as on the normal path.
    // An answer that cannot be derived is reported there.
    let early_gate_answers = alien_deployment::resolve_frozen_gate_answers_from_presence(
        source_stack,
        &if automatic {
            std::collections::HashSet::new()
        } else {
            req.resources
                .iter()
                .map(|resource| resource.id.clone())
                .collect()
        },
        &req.input_values,
        req.platform,
    )
    .unwrap_or_default();
    let early_values = {
        let mut values = early_group_values.clone();
        for (id, value) in &early_gate_answers {
            values.insert(id.clone(), serde_json::Value::Bool(*value));
        }
        values.extend(req.input_values.clone());
        values
    };
    let inactive_by_request = |input: &alien_core::StackInputDefinition| {
        input.when.is_some() && !input.applies(&stack_inputs, &early_values, req.platform)
    };
    if let Some(input) = source_stack.inputs.iter().find(|input| {
        alien_core::is_deployer_secret_input(input)
            && !inactive_by_request(input)
            && req
                .input_values
                .get(&input.id)
                .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
    }) {
        return AlienError::new(ErrorData::BadRequest {
            reason: alien_core::deployer_secret_value_refusal(&input.label),
        })
        .into_response();
    }
    if let Some(existing) = existing_deployment.as_ref() {
        log_previous_setup_not_restored(existing, &req);
    }
    // Decided before the target release's gates are resolved: a rollback delivers the installed
    // setup's resources only, which a gate shared with an added resource would contradict.
    // A cloud stack that rolls back a setup update after its setup was imported registers the
    // setup it had before. The deployment returns to that setup and its release.
    let previous_setup_registered = existing_deployment.as_ref().filter(|existing| {
        existing.import_source.is_some()
            && state.authz.can_import_setup(&subject, existing)
            && previous_setup_to_restore(existing, &req)
                .is_some_and(|previous| update_setup_was_imported(existing, previous))
    });
    // A waiting release can have that setup too. Neither can be written under a running step.
    if let Some(existing) = previous_setup_registered {
        if !(can_reconcile_after_import(existing) || existing.status == "update-pending") {
            if !is_update_or_provisioning_status(&existing.status) {
                // Deleting and the other states keep the immediate refusal.
                return AlienError::new(ErrorData::ImportedDeploymentConflict {
                    reason: format!(
                        "Imported deployment '{}' is currently reconciling; retry setup after it reaches a stable state",
                        existing.id
                    ),
                })
                .into_response();
            }
            // A 5xx, because the control plane retries those until its deadline and refuses a 4xx
            // for good, which would fail the stack's rollback.
            return AlienError::new(ErrorData::ImportedDeploymentBusy {
                reason: format!(
                    "Imported deployment '{}' is applying a setup update; the rollback retries until it settles",
                    existing.id
                ),
            })
            .into_response();
        }
    }
    // The stack is back on its previous setup, so that setup's gate answers count again, also for
    // the waiting release that is installed on it. The update's never do.
    let returned_gate_answers = previous_setup_registered
        .filter(|_| installs_waiting_release)
        .and_then(|existing| previous_setup_to_restore(existing, &req))
        .map(|previous| previous.persisted_gate_answers.clone());
    if let Some(existing) = previous_setup_registered.filter(|_| !installs_waiting_release) {
        let Some(previous) = previous_setup_to_restore(existing, &req) else {
            return ErrorData::internal("previous setup disappeared").into_response();
        };
        let input_values =
            match restored_input_values(existing, previous, &req, &early_group_values) {
                Ok(values) => values,
                Err(error) => return error.into_response(),
            };
        // Only the importers built in here and by the host keep a record of their own over a
        // rollback, so the extension bundles aren't needed, and one that can't be loaded doesn't
        // hold a rollback up.
        let mut importers = alien_infra::ImporterRegistry::built_in();
        (state.host_registrations.importers)(&mut importers);
        let (runtime_metadata, stack_state) = match restore_previous_setup(
            &importers,
            &req,
            existing,
            previous,
            restore_request_digest(&req, &previous.prepared_stack.inputs),
        ) {
            Ok(restored) => restored,
            Err(error) => return error.into_response(),
        };
        let Some(stack_settings) = existing.stack_settings.clone() else {
            return ErrorData::internal("imported deployment is missing stack_settings")
                .into_response();
        };
        tracing::info!(
            deployment_id = %existing.id,
            release_id = ?previous.restore_release_id(),
            "Setup registration returns to the previous setup; deployment targets its release again"
        );
        let setup_metadata = merge_setup_metadata(&existing.setup_metadata, setup_metadata);
        let setup_metadata =
            record_installed_setup_lane(existing, &runtime_metadata, setup_metadata);
        let params = UpdateImportedDeploymentParams {
            stack_settings: stack_settings.clone(),
            stack_state: stack_state.clone(),
            environment_info: existing.environment_info.clone(),
            runtime_metadata,
            setup_metadata,
            current_release_id: previous.restore_release_id().map(str::to_string),
            setup_lane: Some(SetupLane {
                target: previous.setup_target.clone(),
                fingerprint: previous.setup_fingerprint.clone(),
                fingerprint_version: previous.setup_fingerprint_version,
            }),
            activation_status: None,
            schedule_reconciliation: true,
            expected_updated_at: existing.updated_at,
            input_values,
        };
        let update = if let Some(authority) = &verified {
            if !authority.is_current() {
                return ErrorData::forbidden("Verified setup authority expired during preparation")
                    .into_response();
            }
            state
                .deployment_store
                .update_verified_setup_import(&subject, authority, params)
                .await
        } else {
            state
                .deployment_store
                .update_imported_stack_state(&subject, &existing.id, params)
                .await
        };
        let updated = match update {
            Ok(updated) => updated,
            // A sync or the loop wrote the row between the read and this write. A 4xx would fail
            // the stack's rollback for good, so ask the control plane to retry.
            Err(error) if error.code == "DEPLOYMENT_CHANGED_CONCURRENTLY" => {
                return AlienError::new(ErrorData::ImportedDeploymentBusy {
                    reason: format!(
                        "Imported deployment '{}' changed while its rollback registered; retry",
                        existing.id
                    ),
                })
                .into_response();
            }
            Err(error) => return error.into_response(),
        };
        let (deployment_token, deployment_token_expires_at) =
            match response_token(&state, &subject, &req, &updated).await {
                Ok(token) => token,
                Err(response) => return response,
            };
        return (
            StatusCode::OK,
            Json(StackImportResponse {
                deployment_id: updated.id,
                deployment_token,
                deployment_token_expires_at,
                stack_settings,
                stack_state,
            }),
        )
            .into_response();
    }
    if existing_deployment.as_ref().is_some_and(|existing| {
        !installs_waiting_release
            && existing.import_source.is_some()
            && state.authz.can_import_setup(&subject, existing)
            && refuses_replaced_setup(existing, &req)
    }) {
        return AlienError::new(ErrorData::ImportedDeploymentConflict {
            reason: replaced_setup_refusal(req.source_kind),
        })
        .into_response();
    }
    // The registration of the setup the deployment was already returned to, sent again because
    // the answer was lost: nothing to write.
    if let Some(existing) = existing_deployment.as_ref().filter(|existing| {
        existing.import_source.is_some()
            && state.authz.can_import_setup(&subject, existing)
            && restored_setup_registered_again(existing, &req)
    }) {
        let (deployment_token, deployment_token_expires_at) =
            match response_token(&state, &subject, &req, existing).await {
                Ok(token) => token,
                Err(response) => return response,
            };
        let Some(stack_settings) = existing.stack_settings.clone() else {
            return ErrorData::internal("imported deployment is missing stack_settings")
                .into_response();
        };
        return (
            StatusCode::OK,
            Json(StackImportResponse {
                deployment_id: existing.id.clone(),
                deployment_token,
                deployment_token_expires_at,
                stack_settings,
                stack_state: existing
                    .stack_state
                    .clone()
                    .unwrap_or_else(|| StackState::new(req.platform)),
            }),
        )
            .into_response();
    }
    // A cloud stack that rolls a failed setup update back registers the setup it had before. The
    // installation is already that setup, so nothing is imported: refusing it would fail the
    // rollback and leave the customer's stack in a failed state.
    if let Some(existing) = existing_deployment.as_ref().filter(|existing| {
        !installs_waiting_release
            && existing.import_source.is_some()
            && state.authz.can_import_setup(&subject, existing)
            && is_rollback_to_installed_setup(existing, &req)
    }) {
        let (deployment_token, deployment_token_expires_at) =
            match response_token(&state, &subject, &req, existing).await {
                Ok(token) => token,
                Err(response) => return response,
            };
        let Some(stack_settings) = existing.stack_settings.clone() else {
            return ErrorData::internal("imported deployment is missing stack_settings")
                .into_response();
        };
        tracing::info!(
            deployment_id = %existing.id,
            "Setup registration returns to the installed setup; nothing to import"
        );
        return (
            StatusCode::OK,
            Json(StackImportResponse {
                deployment_id: existing.id.clone(),
                deployment_token,
                deployment_token_expires_at,
                stack_settings,
                stack_state: existing
                    .stack_state
                    .clone()
                    .unwrap_or_else(|| StackState::new(req.platform)),
            }),
        )
            .into_response();
    }
    let deferred_resource_ids = std::collections::HashSet::new();
    let delivered_resource_ids: std::collections::HashSet<String> = req
        .resources
        .iter()
        .map(|resource| resource.id.clone())
        .collect();
    let imported_gate_answers = match alien_deployment::resolve_frozen_gate_answers_from_presence(
        source_stack,
        if automatic {
            &deferred_resource_ids
        } else {
            &delivered_resource_ids
        },
        &req.input_values,
        req.platform,
    ) {
        Ok(answers) => answers,
        Err(e) => return e.into_response(),
    };
    let frozen_gating = alien_deployment::frozen_gating_inputs(source_stack, req.platform);
    if let Err(e) =
        alien_deployment::enforce_frozen_gate_fixity(alien_deployment::FrozenGateFixityCheck {
            persisted: &imported_gate_answers,
            stack: source_stack,
            still_frozen_gating: &frozen_gating,
            existing_resource_ids: &delivered_resource_ids,
            input_values: &req.input_values,
        })
    {
        return e.into_response();
    }
    // Deployment credentials cannot read group configuration. A re-registration
    // replaces the input map, so saved answers cannot satisfy missing required values.
    let needs_group_values = !matches!(subject.scope, Scope::Deployment { .. })
        && stack_inputs.iter().any(|input| {
            (input
                .provided_by
                .contains(&alien_core::StackInputProvider::Deployer)
                || stack_inputs.iter().any(|dependent| {
                    req.input_values.contains_key(&dependent.id)
                        && dependent
                            .when
                            .as_ref()
                            .is_some_and(|condition| condition.input == input.id)
                }))
                && input.kind != alien_core::StackInputKind::Secret
                && input.applies_to(req.platform)
                && !req.input_values.contains_key(&input.id)
                && !imported_gate_answers.contains_key(&input.id)
        });
    let dg = if needs_group_values {
        match state
            .deployment_store
            .get_deployment_group(&subject, &deployment_group_id)
            .await
        {
            Ok(Some(dg)) => Some(dg),
            Ok(None) => return ErrorData::not_found_group(&deployment_group_id).into_response(),
            Err(error) => return error.into_response(),
        }
    } else {
        None
    };
    let mut validation_values = dg
        .as_ref()
        .map_or_else(HashMap::new, |dg| dg.setup.input_values.clone());
    for (id, value) in &imported_gate_answers {
        validation_values.insert(id.clone(), serde_json::Value::Bool(*value));
    }
    validation_values.extend(req.input_values.clone());
    req.input_values.retain(|id, _| {
        stack_inputs
            .iter()
            .find(|input| input.id == *id)
            .is_none_or(|input| {
                input.when.is_none()
                    || input.applies(&stack_inputs, &validation_values, req.platform)
            })
    });
    // Generated secrets are developer-owned and never setup parameters, so a
    // setup caller must not be able to set or replace one.
    if let Err(e) =
        crate::generated_inputs::reject_generated_input_values(&stack_inputs, &req.input_values)
    {
        return e.into_response();
    }

    // A deployer secret lives only in the customer's own secret store; the
    // import never carries its value.
    if let Some(input) = source_stack.inputs.iter().find(|input| {
        alien_core::is_deployer_secret_input(input)
            && req
                .input_values
                .get(&input.id)
                .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
    }) {
        return AlienError::new(ErrorData::BadRequest {
            reason: alien_core::deployer_secret_value_refusal(&input.label),
        })
        .into_response();
    }
    let mut validation_inputs = stack_inputs.clone();
    if existing_deployment
        .as_ref()
        .is_some_and(|existing| !is_pending_setup_reservation(existing, &release.id))
        && matches!(subject.scope, Scope::DeploymentGroup { .. })
    {
        // An older setup template may re-register against a newer release. It
        // cannot supply inputs added since it was generated. Deployment tokens
        // still require complete answers because they replace the saved values.
        for input in &mut validation_inputs {
            if !req.input_values.contains_key(&input.id) {
                input.required = false;
            }
        }
    }
    if let Err(error) = alien_core::validate_stack_import_input_values(
        &validation_inputs,
        &validation_values,
        req.platform,
    ) {
        return error.into_response();
    }
    // Delivery evaluates conditions from saved answers, so preserve the same
    // controller answers used during registration, including group-provided false.
    for condition in stack_inputs.iter().filter_map(|input| input.when.as_ref()) {
        if let Some(value) = validation_values.get(&condition.input) {
            req.input_values
                .entry(condition.input.clone())
                .or_insert_with(|| value.clone());
        }
    }
    // The strips run BEFORE the mutations, exactly like the deployment
    // paths: a declined frozen resource never existed, so nothing may be
    // derived from it — no service-account grants, no profile entries — and
    // a live resource dominated by a declined frozen gate goes with it, or
    // its links to the stripped sibling would dangle through the template
    // preflights. Live-only gates resolve after the mutations, below.
    let declared_stack = source_stack;
    let source_stack = alien_deployment::strip_frozen_declines_with_compute_settings(
        source_stack.clone(),
        &imported_gate_answers,
        &frozen_gating,
        req.stack_settings.compute.as_mut(),
        req.platform,
    );

    let installed = existing_deployment
        .as_ref()
        .filter(|existing| !is_pending_setup_reservation(existing, &release.id));
    let mut prepared_settings = req.stack_settings.clone();
    if let Some(existing) = installed.filter(|_| state.deployment_store.keeps_compute_over_setup())
    {
        if let Some(mut kept) =
            compute_kept_over_setup(existing, Some(&release.id), &req.stack_settings)
        {
            drop_sizes_of_removed_containers(&mut kept, &source_stack);
            prepared_settings.compute = Some(kept);
        }
    }
    let prepared_stack =
        match prepare_registered_stack(source_stack.clone(), &req, &prepared_settings, installed)
            .await
        {
            Ok(stack) => stack,
            Err(e) => return e.into_response(),
        };

    if let Err(error) = migrate_legacy_remote_bindings_handoff(&mut req, &prepared_stack) {
        return error.into_response();
    }

    if let Err(error) = check_import_handoff(
        &req,
        &prepared_stack,
        import_handoff_advice(installed.filter(|_| verified.is_some()), &release, &req),
    ) {
        return error.into_response();
    }

    // A verified import's subject carries no bearer and reads no project, so it fetches the
    // bundles as the manager, as `get_verified_setup_release` fetches the release: only those
    // the release the cloud record pins uses, in its project.
    let bundle_caller = if verified.is_some() {
        Subject::system()
    } else {
        subject.clone()
    };
    let registries = match state
        .registries(&bundle_caller, &release.project_id, &prepared_stack)
        .await
    {
        Ok(registries) => registries,
        Err(e) => return e.into_response(),
    };
    let mut stack_state = match alien_infra::run_hooks({
        let (req, stack) = (req.clone(), prepared_stack.clone());
        move || build_stack_state(&registries.importers, &req, &stack)
    })
    .await
    .context(ErrorData::InternalError {
        message: "The stack's extension hooks stopped while importing the stack".to_string(),
    })
    .and_then(|stack_state| stack_state)
    {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let prepared_stack = match alien_deployment::strip_declined_live_resources(
        prepared_stack,
        &req.input_values,
        &imported_gate_answers,
        &frozen_gating,
        req.platform,
    ) {
        Ok(stack) => stack,
        Err(e) => return e.into_response(),
    };
    let environment_info = infer_import_environment_info(&req);
    if let Some(existing) = existing_deployment {
        if existing.import_source.is_none() {
            return AlienError::new(ErrorData::DeploymentNameConflict {
                name: deployment_name.clone(),
                deployment_group_id: deployment_group_id.clone(),
            })
            .into_response();
        }
        if !state.authz.can_import_setup(&subject, &existing) {
            return ErrorData::forbidden("Cannot update imported deployment in this group")
                .into_response();
        }
        if let Some(old) = existing
            .runtime_metadata
            .as_ref()
            .and_then(|metadata| metadata.prepared_stack.as_ref())
        {
            if let Err(error) = alien_preflights::runner::validate_gate_platform_changes(
                old,
                declared_stack,
                req.platform,
            ) {
                return error.into_response();
            }
        }
        if let Err(error) = validate_gcp_federation_handoff(&req, Some(&existing.id)) {
            return error.into_response();
        }
        // Setup never knows the source ranges, so an import keeps the stored list;
        // only an explicit settings change sets or clears it.
        if let Some(stored) = existing.stack_settings.as_ref() {
            req.stack_settings.endpoint_source_ranges = stored.endpoint_source_ranges.clone();
        }
        if existing
            .stack_settings
            .as_ref()
            .is_some_and(|settings| settings.endpoint_access != req.stack_settings.endpoint_access)
        {
            return ErrorData::bad_request(
                    "Endpoint access cannot change after setup. Create a new deployment to change endpoint access.",
                ).into_response();
        }
        if let Err(error) = validate_reserved_setup_management(&req, &existing) {
            return error.into_response();
        }
        // A compute update can grow a volume without the setup source
        // learning about it, so its stale lower value keeps the installed
        // capacity instead of failing the next update as a shrink.
        if let Some(compute) = req.stack_settings.compute.as_mut() {
            for kept in keep_volume_sizes_over_setup_source(
                compute,
                existing.stack_state.as_ref(),
                existing
                    .stack_settings
                    .as_ref()
                    .and_then(|settings| settings.compute.as_ref()),
            ) {
                // WARN, not INFO: the stored size silently differs from what the setup
                // source says until its parameter or config is updated.
                warn!(
                    deployment_id = %existing.id,
                    container_id = %kept.container_id,
                    requested_gib = kept.requested_gib,
                    kept_gib = kept.kept_gib,
                    "Setup registration asked for a smaller volume than the deployment has; keeping the larger size. Update the setup source to the kept size"
                );
            }
        }
        // This write replaces the stored map and the request never carries
        // a generated secret, so keep the value the deployment holds.
        crate::generated_inputs::carry_stored_generated_input_values(
            &stack_inputs,
            req.platform,
            &existing.input_values,
            &mut req.input_values,
        );
        if !setup_contract_lane_matches(&existing, &req) {
            return AlienError::new(ErrorData::ImportedDeploymentConflict {
                    reason: format!(
                        "Imported deployment '{}' was installed for a different setup target or setup fingerprint version. Import it as a different deployment.",
                        existing.id
                    ),
                })
                .into_response();
        }
        let activates_setup_reservation = is_pending_setup_reservation(&existing, &release.id);
        match setup_registration_replay(&existing.setup_metadata, &setup_metadata) {
            SetupRegistrationReplay::Exact => {
                let (deployment_token, deployment_token_expires_at) =
                    match response_token(&state, &subject, &req, &existing).await {
                        Ok(token) => token,
                        Err(response) => return response,
                    };
                let Some(stack_settings) = existing.stack_settings else {
                    return ErrorData::internal("imported deployment is missing stack_settings")
                        .into_response();
                };
                return (
                    StatusCode::OK,
                    Json(StackImportResponse {
                        deployment_id: existing.id,
                        deployment_token,
                        deployment_token_expires_at,
                        stack_settings,
                        stack_state,
                    }),
                )
                    .into_response();
            }
            SetupRegistrationReplay::Conflict => {
                return AlienError::new(ErrorData::ImportedDeploymentConflict {
                        reason: format!(
                            "Setup registration operation for deployment '{}' was replayed with a different payload",
                            existing.id
                        ),
                    })
                    .into_response();
            }
            SetupRegistrationReplay::None => {}
        }
        if !activates_setup_reservation {
            if let Some(installed_settings) = existing.stack_settings.as_ref() {
                if let Err(error) =
                    refuse_management_permission_changes(&source_stack, installed_settings, &req)
                        .await
                {
                    return error.into_response();
                }
            }
        }
        let has_registration_operation = setup_metadata
            .as_ref()
            .and_then(|metadata| metadata.get(SETUP_REGISTRATION_OPERATION_ID))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|operation_id| !operation_id.is_empty());
        // In a stable state, an unchanged import with a registration
        // operation still goes through the write below, which records that
        // operation as the new replay baseline. While the deployment is
        // reconciling that write is refused, so an unchanged import, such as
        // a setup source rolling back to what is installed, succeeds here
        // and writes nothing.
        if (!has_registration_operation
            || (!activates_setup_reservation && !can_reconcile_after_import(&existing)))
            && is_idempotent_import(&existing, &stack_state, &release.id, &req)
        {
            let (deployment_token, deployment_token_expires_at) =
                match response_token(&state, &subject, &req, &existing).await {
                    Ok(token) => token,
                    Err(response) => return response,
                };
            let Some(stack_settings) = existing.stack_settings else {
                return ErrorData::internal("imported deployment is missing stack_settings")
                    .into_response();
            };
            let stack_state = existing.stack_state.unwrap_or(stack_state);
            return (
                StatusCode::OK,
                Json(StackImportResponse {
                    deployment_id: existing.id,
                    deployment_token,
                    deployment_token_expires_at,
                    stack_settings,
                    stack_state,
                }),
            )
                .into_response();
        }
        if !activates_setup_reservation {
            if let Some(existing_stack_state) = existing.stack_state.as_ref() {
                let automatic_setup = existing
                    .runtime_metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.automatic_setup);
                let (state, req, stack, existing_stack_state) = (
                    state.clone(),
                    req.clone(),
                    prepared_stack.clone(),
                    existing_stack_state.clone(),
                );
                let registries = match state
                    .registries(&bundle_caller, &release.project_id, &stack)
                    .await
                {
                    Ok(registries) => registries,
                    Err(error) => return error.into_response(),
                };
                stack_state = match alien_infra::run_hooks(move || {
                    merge_reimported_stack_state(
                        &registries.importers,
                        &req,
                        &stack,
                        &existing_stack_state,
                        stack_state,
                        automatic_setup,
                    )
                })
                .await
                .context(ErrorData::InternalError {
                    message:
                        "The stack's extension hooks stopped while merging the reimported stack"
                            .to_string(),
                })
                .and_then(|stack_state| stack_state)
                {
                    Ok(state) => state,
                    Err(error) => return error.into_response(),
                };
            }
        }
        // The setup of the release that waits, once no step runs, from a rollback or a plain setup
        // run: it replaces the queued update, and is written only if the row hasn't changed since
        // it was read. A row that can't tell isn't written.
        let installs_over_queued_update = installs_waiting_release
            && existing.status == "update-pending"
            && existing.updated_at.is_some();
        if !activates_setup_reservation
            && !installs_over_queued_update
            && !can_accept_reimport(&existing, &stack_state, &release.id, &req)
        {
            // The installed setup and release registered again while an update applies, with the
            // update's release wanted: a rollback registration. It is answered as retryable, so a
            // caller that retries gets through once the update settles. A caller's retries are
            // bounded (a CloudFormation custom resource retries for a few minutes and then fails
            // at its service timeout), so an apply longer than that still ends in a failed rollback.
            if is_installed_setup_registered_while_reconciling(&existing, &release.id, &req) {
                return AlienError::new(ErrorData::ImportedDeploymentBusy {
                    reason: format!(
                        "Imported deployment '{}' is reconciling; the registration retries until it settles",
                        existing.id
                    ),
                })
                .into_response();
            }
            return AlienError::new(ErrorData::ImportedDeploymentConflict {
                    reason: format!(
                        "Imported deployment '{}' is not in a re-importable state and the payload is not idempotent",
                        existing.id
                    ),
                })
                .into_response();
        }
        if !activates_setup_reservation
            && !installs_over_queued_update
            && !can_reconcile_after_import(&existing)
        {
            // The same setup and release as the installed ones, such as a rollback registration
            // CloudFormation sends again after one that already returned the deployment: it
            // settles into an unchanged import, so it waits (a 5xx is retried) instead of failing.
            if is_installed_setup_registered_while_reconciling(&existing, &release.id, &req) {
                return AlienError::new(ErrorData::ImportedDeploymentBusy {
                    reason: format!(
                        "Imported deployment '{}' is reconciling; the registration retries until it settles",
                        existing.id
                    ),
                })
                .into_response();
            }
            return AlienError::new(ErrorData::ImportedDeploymentConflict {
                    reason: format!(
                        "Imported deployment '{}' is currently reconciling; retry setup after it reaches a stable state",
                        existing.id
                    ),
                })
                .into_response();
        }
        // A frozen gate is answered once. Refusing a changed answer HERE
        // — inside the registration the setup artifact calls
        // synchronously — is what makes a CloudFormation parameter edit
        // roll the whole stack update back: the custom resource fails,
        // and CloudFormation restores whatever its conditionals just
        // created or deleted.
        let persisted_answers = returned_gate_answers.clone().unwrap_or_else(|| {
            existing
                .runtime_metadata
                .as_ref()
                .map(|metadata| metadata.persisted_gate_answers.clone())
                .unwrap_or_default()
        });
        for (input_id, imported_answer) in &imported_gate_answers {
            if automatic {
                continue;
            }
            if let Some(persisted) = persisted_answers.get(input_id) {
                // Setup may turn a recorded decline into a yes; it never
                // turns a yes into a no.
                if persisted != imported_answer && *persisted {
                    return AlienError::new(alien_deployment::ErrorData::FrozenGateAnswerChanged {
                        input_id: input_id.clone(),
                        persisted: *persisted,
                        requested: *imported_answer,
                    })
                    .into_response();
                }
            }
        }
        let returned_gate_answers = returned_gate_answers.map(|mut answers| {
            for (input_id, imported_answer) in &imported_gate_answers {
                *answers.entry(input_id.clone()).or_insert(false) |= *imported_answer;
            }
            answers
        });
        let mut runtime_metadata = if activates_setup_reservation {
            import_runtime_metadata(&prepared_stack, imported_gate_answers)
        } else {
            match reimport_runtime_metadata(
                &existing,
                &prepared_stack,
                &stack_state,
                &release.id,
                &req,
                imported_gate_answers,
            ) {
                Ok(metadata) => metadata,
                Err(error) => return error.into_response(),
            }
        };
        if let Some(answers) = returned_gate_answers {
            runtime_metadata.persisted_gate_answers = answers;
        }
        if automatic {
            runtime_metadata.automatic_setup = true;
            runtime_metadata.initial_setup_authority =
                alien_core::InitialSetupAuthority::DirectSetup;
        }
        let should_reconcile = !activates_setup_reservation
            && import_changes_deployment(
                &existing,
                &stack_state,
                &environment_info,
                &runtime_metadata,
                &release.id,
                &req,
            );
        let activation_status = activates_setup_reservation
            .then(|| initial_import_status(&prepared_stack, &stack_state));
        let setup_metadata = merge_setup_metadata(&existing.setup_metadata, setup_metadata);
        let setup_metadata =
            record_installed_setup_lane(&existing, &runtime_metadata, setup_metadata);
        let params = UpdateImportedDeploymentParams {
            stack_settings: req.stack_settings.clone(),
            stack_state: stack_state.clone(),
            environment_info: environment_info.clone(),
            runtime_metadata: runtime_metadata.clone(),
            setup_metadata,
            current_release_id: Some(release.id.clone()),
            setup_lane: Some(SetupLane {
                target: req.setup_target.clone(),
                fingerprint: req.setup_fingerprint.clone(),
                fingerprint_version: req.setup_fingerprint_version,
            }),
            activation_status,
            schedule_reconciliation: should_reconcile,
            expected_updated_at: installs_over_queued_update
                .then_some(existing.updated_at)
                .flatten(),
            input_values: req.input_values.clone(),
        };
        let update = if let Some(authority) = &verified {
            if !authority.is_current() {
                return ErrorData::forbidden("Verified setup authority expired during preparation")
                    .into_response();
            }
            state
                .deployment_store
                .update_verified_setup_import(&subject, authority, params)
                .await
        } else {
            state
                .deployment_store
                .update_imported_stack_state(&subject, &existing.id, params)
                .await
        };
        let updated = match update {
            Ok(d) => d,
            Err(error)
                if installs_over_queued_update
                    && error.code == "DEPLOYMENT_CHANGED_CONCURRENTLY" =>
            {
                return AlienError::new(ErrorData::ImportedDeploymentBusy {
                    reason: format!(
                        "Imported deployment '{}' changed while its setup registered; retry",
                        existing.id
                    ),
                })
                .into_response();
            }
            Err(e) => return e.into_response(),
        };

        let (deployment_token, deployment_token_expires_at) =
            match response_token(&state, &subject, &req, &updated).await {
                Ok(token) => token,
                Err(response) => return response,
            };
        let stack_settings = match updated.stack_settings {
            Some(settings) => settings,
            None => {
                return ErrorData::internal("imported deployment is missing stack_settings")
                    .into_response();
            }
        };
        return (
            StatusCode::OK,
            Json(StackImportResponse {
                deployment_id: updated.id,
                deployment_token,
                deployment_token_expires_at,
                stack_settings,
                stack_state,
            }),
        )
            .into_response();
    }

    if let Err(error) = validate_gcp_federation_handoff(&req, None) {
        return error.into_response();
    }

    // The deployment could have been deleted during preparation. Do not turn
    // a re-registration into a new deployment or issue a replacement credential.
    if matches!(subject.scope, Scope::Deployment { .. }) {
        return ErrorData::forbidden("A deployment token cannot create a deployment")
            .into_response();
    }
    let runtime_metadata = import_runtime_metadata(&prepared_stack, imported_gate_answers);

    let dg = match dg {
        Some(dg) => dg,
        None => match state
            .deployment_store
            .get_deployment_group(&subject, &deployment_group_id)
            .await
        {
            Ok(Some(dg)) => dg,
            Ok(None) => return ErrorData::not_found_group(&deployment_group_id).into_response(),
            Err(error) => return error.into_response(),
        },
    };

    let create_ctx = crate::auth::DeploymentCreateCtx {
        workspace_id: &dg.workspace_id,
        project_id: &dg.project_id,
        deployment_group_id: Some(&deployment_group_id),
    };
    if !state.authz.can_create_deployment(&subject, create_ctx) {
        return ErrorData::forbidden("Cannot import deployment into this group").into_response();
    }

    if dg.deployment_count >= dg.max_deployments {
        return AlienError::new(ErrorData::MaxDeploymentsReached {
            deployment_group_id: deployment_group_id.clone(),
            max_deployments: dg.max_deployments,
        })
        .into_response();
    }

    crate::generated_inputs::generate_missing_input_values(
        &stack_inputs,
        req.platform,
        &mut req.input_values,
    );

    let (raw_token, key_prefix, key_hash) = ids::generate_token(TokenType::Deployment.prefix());

    let params = CreateImportedDeploymentParams {
        deployment_protocol_version: alien_core::deployment_protocol_version_for_platform(
            req.platform,
            req.base_platform,
        ),
        name: deployment_name,
        deployment_group_id: deployment_group_id.clone(),
        platform: req.platform,
        base_platform: req.base_platform,
        stack_settings: req.stack_settings.clone(),
        stack_state: stack_state.clone(),
        environment_info,
        runtime_metadata,
        status: initial_import_status(&prepared_stack, &stack_state),
        current_release_id: None,
        desired_release_id: Some(release.id.clone()),
        import_source: req.source_kind,
        setup_metadata,
        setup_target: req.setup_target.clone(),
        setup_fingerprint: req.setup_fingerprint.clone(),
        setup_fingerprint_version: req.setup_fingerprint_version,
        deployment_token: Some(raw_token.clone()),
        management_config: req.management_config.clone(),
        input_values: req.input_values.clone(),
    };

    let created = match state
        .deployment_store
        .create_with_state(&subject, params)
        .await
    {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };

    if let Err(e) = state
        .token_store
        .create_token(CreateTokenParams {
            token_type: TokenType::Deployment,
            key_prefix,
            key_hash,
            deployment_group_id: Some(deployment_group_id),
            deployment_id: Some(created.id.clone()),
        })
        .await
    {
        return e.into_response();
    }

    let stack_settings = match created.stack_settings {
        Some(settings) => settings,
        None => {
            return ErrorData::internal("created deployment is missing stack_settings")
                .into_response();
        }
    };
    (
        StatusCode::CREATED,
        Json(StackImportResponse {
            deployment_id: created.id,
            deployment_token: Some(raw_token),
            deployment_token_expires_at: None,
            stack_settings,
            stack_state,
        }),
    )
        .into_response()
}

async fn lookup_import_deployment(
    state: &AppState,
    subject: &Subject,
    group_id: &str,
    name: &str,
) -> Result<Option<DeploymentRecord>, alien_error::AlienError> {
    if subject.role == Role::VerifiedSetupImporter {
        let Scope::Deployment { deployment_id, .. } = &subject.scope else {
            return Ok(None);
        };
        return Ok(state
            .deployment_store
            .get_deployment(subject, deployment_id)
            .await?
            .filter(|deployment| {
                deployment.name == name
                    && deployment.deployment_group_id == group_id
                    && crate::auth::verified_setup::permits_import(subject, deployment)
            }));
    }
    state
        .deployment_store
        .get_deployment_by_name(subject, group_id, name)
        .await
}

/// Return the credential a setup driver must persist after registration.
///
/// A deployment-scoped caller already presented the durable credential for
/// this exact deployment. Echo it from request scope rather than requiring a
/// deployment store to expose plaintext credentials.
fn response_deployment_token(subject: &Subject, deployment: &DeploymentRecord) -> Option<String> {
    if subject.role == Role::VerifiedSetupImporter {
        return None;
    }
    match &subject.scope {
        Scope::Deployment { deployment_id, .. }
            if deployment_id == &deployment.id && !subject.bearer_token.is_empty() =>
        {
            Some(subject.bearer_token.clone())
        }
        _ => deployment.deployment_token.clone(),
    }
}

/// The token the import answers with, and when it expires.
///
/// An enrolled Operator retires the deployment's own key, so the key a
/// deployment group's install credential would be handed on a rerun no longer
/// works. A caller that says it accepts a short-lived key then gets a 15-minute
/// setup key instead, which it uses for this run only. Callers that do not say
/// so, and every other kind of caller, get what they always got.
async fn response_token(
    state: &AppState,
    subject: &Subject,
    req: &StackImportRequest,
    deployment: &DeploymentRecord,
) -> Result<(Option<String>, Option<chrono::DateTime<chrono::Utc>>), Response> {
    let token = response_deployment_token(subject, deployment);
    if !req.accepts_short_lived_deployment_token || subject.role != Role::DeploymentGroupDeployer {
        return Ok((token, None));
    }
    let Some(verifier) = state.runtime_identity.as_ref() else {
        return Ok((token, None));
    };
    match verifier.issue_setup_credential_for_group(deployment).await {
        Ok(issued) => Ok((Some(issued.token), Some(issued.expires_at))),
        Err(error) if error.retryable => {
            Err(AlienError::new(ErrorData::AuthenticationUnavailable).into_response())
        }
        // No live Operator key: the install key is still current, or there is
        // no Operator. The response is what it was before.
        Err(_) => Ok((token, None)),
    }
}

/// PR #156 carried the Remote Bindings identity inside the management import
/// payload. Keep already-generated setup artifacts usable while new packages
/// register the identity as its own setup-owned resource.
fn migrate_legacy_remote_bindings_handoff(
    req: &mut StackImportRequest,
    stack: &Stack,
) -> crate::error::Result<()> {
    const BINDINGS_ID: &str = "access";
    if !stack.resources.contains_key(BINDINGS_ID)
        || req
            .resources
            .iter()
            .any(|resource| resource.id == BINDINGS_ID)
    {
        return Ok(());
    }
    let Some(management) = req
        .resources
        .iter()
        .find(|resource| resource.resource_type == RemoteStackManagement::RESOURCE_TYPE)
    else {
        return Ok(());
    };

    let import_data = match req.base_platform.unwrap_or(req.platform) {
        Platform::Aws => {
            let legacy: alien_core::AwsRemoteStackManagementImportData =
                serde_json::from_value(management.import_data.clone()).map_err(|error| {
                    ErrorData::bad_request(format!(
                        "Invalid legacy AWS management handoff: {error}"
                    ))
                })?;
            let Some(role_arn) = legacy.remote_bindings_role_arn else {
                return Ok(());
            };
            serde_json::to_value(alien_core::AwsRemoteBindingsImportData {
                role_name: role_arn.rsplit('/').next().unwrap_or(&role_arn).to_string(),
                role_arn,
            })
        }
        Platform::Azure => {
            let legacy: alien_core::AzureRemoteStackManagementImportData =
                serde_json::from_value(management.import_data.clone()).map_err(|error| {
                    ErrorData::bad_request(format!(
                        "Invalid legacy Azure management handoff: {error}"
                    ))
                })?;
            let (Some(identity_id), Some(client_id)) = (
                legacy.remote_bindings_identity_id,
                legacy.remote_bindings_client_id,
            ) else {
                return Ok(());
            };
            serde_json::to_value(alien_core::AzureRemoteBindingsImportData {
                identity_id,
                client_id,
                principal_id: String::new(),
                tenant_id: legacy.tenant_id,
            })
        }
        _ => return Ok(()),
    }
    .map_err(|error| {
        ErrorData::bad_request(format!(
            "Failed to migrate legacy Remote Bindings handoff: {error}"
        ))
    })?;

    req.resources.push(ImportedResource {
        id: BINDINGS_ID.to_string(),
        resource_type: alien_core::RemoteBindings::RESOURCE_TYPE,
        import_data,
    });
    Ok(())
}

/// A refused re-import answers 400 without the reason in the manager log, so
/// record a fixed site name and the error variant (never the message).
fn refused_reimport(site: &'static str, reason: String) -> AlienError<ErrorData> {
    tracing::info!(
        site,
        variant = "BadRequest",
        "Re-import of the setup registration refused"
    );
    AlienError::new(ErrorData::BadRequest { reason })
}

fn merge_reimported_stack_state(
    importers: &alien_infra::ImporterRegistry,
    req: &StackImportRequest,
    stack: &Stack,
    existing: &StackState,
    mut imported: StackState,
    automatic_setup: bool,
) -> crate::error::Result<StackState> {
    for resource in &req.resources {
        let Some(existing_resource) = existing.resources.get(&resource.id) else {
            continue;
        };
        let imported_resource = imported.resources.remove(&resource.id).ok_or_else(|| {
            refused_reimport(
                "generated_state_missing_resource",
                format!(
                    "Imported resource '{}' is missing from generated state",
                    resource.id
                ),
            )
        })?;
        if existing_resource.resource_type != imported_resource.resource_type {
            return Err(refused_reimport("resource_type_mismatch", format!(
                    "Cannot re-import resource '{}': existing type '{}' does not match imported type '{}'",
                    resource.id, existing_resource.resource_type, imported_resource.resource_type
                )));
        }
        let platform = import_platform_for_resource(importers, req, &resource.resource_type);
        if existing_resource
            .controller_platform
            .is_some_and(|existing_platform| existing_platform != platform)
        {
            return Err(refused_reimport("controller_platform_mismatch", format!(
                    "Cannot re-import resource '{}': existing controller platform does not match '{}'",
                    resource.id, platform
                )));
        }
        let entry = stack.resources.get(&resource.id).ok_or_else(|| {
            refused_reimport(
                "resource_absent_from_prepared_stack",
                format!(
                    "Imported resource '{}' is absent from the prepared stack",
                    resource.id
                ),
            )
        })?;
        let mut merged = importers
            .merge_reimport(
                &resource.resource_type,
                platform,
                existing_resource.clone(),
                imported_resource,
                &ImportContext {
                    resource_id: &resource.id,
                    platform,
                    region: &req.region,
                    stack_settings: &req.stack_settings,
                    management_config: req.management_config.as_ref(),
                    resource: entry,
                },
            )
            .map_err(|error| {
                refused_reimport(
                    "merge_reimport_failed",
                    format!(
                        "Failed to merge re-imported resource '{}': {}",
                        resource.id, error.message
                    ),
                )
            })?;
        merged.dependencies = entry.combined_dependencies();
        imported.resources.insert(resource.id.clone(), merged);
    }

    // The package replaces the state of resources it emits. In automatic mode
    // it omits application infrastructure, including Frozen resources and
    // resources that a later release is still deleting. Keep those controller
    // states even when the resource is absent from the current prepared stack.
    if automatic_setup {
        for (resource_id, resource) in &existing.resources {
            if !imported.resources.contains_key(resource_id)
                && !alien_core::is_automatic_setup_package_resource_type(
                    &resource.resource_type,
                    req.base_platform.unwrap_or(req.platform),
                )
            {
                imported
                    .resources
                    .insert(resource_id.clone(), resource.clone());
            }
        }
    } else {
        // For manual setup, omission removes setup-owned resources. Only Live
        // runtime resources survive an incomplete package registration.
        preserve_live_runtime_state(stack, existing, &mut imported);
    }

    Ok(imported)
}

fn preserve_live_runtime_state(stack: &Stack, existing: &StackState, imported: &mut StackState) {
    for (resource_id, entry) in stack.resources() {
        if entry.lifecycle != alien_core::ResourceLifecycle::Live
            || imported.resources.contains_key(resource_id)
        {
            continue;
        }
        if let Some(existing_resource) = existing.resources.get(resource_id) {
            imported
                .resources
                .insert(resource_id.clone(), existing_resource.clone());
        }
    }
}

fn assert_supported_import_region(
    config: &crate::config::ManagerConfig,
    req: &StackImportRequest,
) -> crate::error::Result<()> {
    let setup_platform = req.base_platform.unwrap_or(req.platform);
    if setup_platform != Platform::Aws || config.supported_aws_regions.is_empty() {
        return Ok(());
    }

    if config
        .supported_aws_regions
        .iter()
        .any(|supported| supported == &req.region)
    {
        return Ok(());
    }

    Err(ErrorData::bad_request(format!(
        "Unsupported AWS region '{}' for stack import. Supported regions: {}",
        req.region,
        config.supported_aws_regions.join(", ")
    )))
}

fn parse_stack_import_request(raw: serde_json::Value) -> crate::error::Result<StackImportRequest> {
    let found_version = raw
        .get("setupImportFormatVersion")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|version| *version > 0)
        .ok_or_else(|| {
            AlienError::new(ErrorData::IncompatibleSetupImport {
                found_version: 0,
                min_supported_version: MIN_SUPPORTED_SETUP_IMPORT_FORMAT_VERSION,
                current_version: MAX_SUPPORTED_SETUP_IMPORT_FORMAT_VERSION,
                repair: "Use a setup package that emits setupImportFormatVersion, or upgrade the setup package."
                    .to_string(),
            })
        })?;

    if !(MIN_SUPPORTED_SETUP_IMPORT_FORMAT_VERSION..=MAX_SUPPORTED_SETUP_IMPORT_FORMAT_VERSION)
        .contains(&found_version)
    {
        return Err(AlienError::new(ErrorData::IncompatibleSetupImport {
            found_version,
            min_supported_version: MIN_SUPPORTED_SETUP_IMPORT_FORMAT_VERSION,
            current_version: MAX_SUPPORTED_SETUP_IMPORT_FORMAT_VERSION,
            repair: "Use a setup package compatible with this manager, or upgrade the manager."
                .to_string(),
        }));
    }

    // Never allow a new binding format to travel under an older envelope. The
    // same parser handles initial registration and updates to existing setups.
    let managed_postgres = raw
        .get("resources")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|resources| {
            resources.iter().any(|resource| {
                resource.get("type").and_then(serde_json::Value::as_str) == Some("postgres")
                    && resource.pointer("/importData/managedPassword")
                        == Some(&serde_json::Value::Bool(true))
            })
        });
    if managed_postgres
        && found_version < alien_core::import::MANAGED_POSTGRES_SETUP_IMPORT_FORMAT_VERSION
    {
        return Err(AlienError::new(ErrorData::IncompatibleSetupImport {
            found_version,
            min_supported_version: alien_core::import::MANAGED_POSTGRES_SETUP_IMPORT_FORMAT_VERSION,
            current_version: MAX_SUPPORTED_SETUP_IMPORT_FORMAT_VERSION,
            repair: "Regenerate the setup package with managed database credential support, and upgrade the manager before applying it.".to_string(),
        }));
    }

    serde_json::from_value(raw).map_err(|err| {
        AlienError::new(ErrorData::BadRequest {
            reason: format!("Invalid stack import payload: {err}"),
        })
    })
}

/// Whether `req` registers the setup `existing` ran before its pending setup update.
///
/// An imported update records its authorization and leaves the installed stack as the baseline
/// until the update is applied. While one is pending, a registration that is not the update's own
/// artifact and delivers exactly the baseline's setup-owned resources is the stack returning to
/// the installed setup. Anything else, including a registration that differs in a single
/// resource, still goes through the full import and its checks.
fn is_rollback_to_installed_setup(existing: &DeploymentRecord, req: &StackImportRequest) -> bool {
    let Some(metadata) = existing.runtime_metadata.as_ref() else {
        return false;
    };
    let (Some(baseline), Some(authorization)) = (
        metadata.prepared_stack.as_ref(),
        metadata.setup_update_authorization.as_ref(),
    ) else {
        return false;
    };
    // Exactly the installed artifact: a corrected update is a different artifact, even when it
    // keeps every resource id.
    existing.setup_target.as_deref() == Some(req.setup_target.as_str())
        && installed_setup_lane(existing)
            == Some((
                req.setup_fingerprint.as_str(),
                u64::from(req.setup_fingerprint_version),
            ))
        && req.setup_fingerprint != authorization.setup_fingerprint
        && validate_import_handoff(req, baseline).is_ok()
}

/// Whether `req` installs `release`, the one `existing` waits to move to, with that release's own
/// setup.
///
/// The recorded previous setup, the release it ran and the update that replaced it are the two
/// ends of a rollback, so a registration that names either of those releases is not this. A
/// waiting release with another setup is not this either: then `req` is an older setup.
///
/// The exception is CloudFormation, for the release the recorded setup ran. A stack that rolls back
/// does so while the update is still the wanted release, so when the older one is wanted, a stack
/// update installs it, and that update needs its own way back. Terraform goes back by pinning the
/// older release and applying again, which looks the same, so there it stays a rollback.
pub fn registers_waiting_release(
    existing: &DeploymentRecord,
    release: &crate::traits::ReleaseRecord,
    req: &StackImportRequest,
) -> bool {
    let Some(previous) = existing
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.previous_setup.as_ref())
    else {
        return false;
    };
    existing.desired_release_id.as_deref() == Some(release.id.as_str())
        && existing.current_release_id.as_deref() != Some(release.id.as_str())
        && (previous.restore_release_id() != Some(release.id.as_str())
            || req.source_kind == Some(alien_core::ImportSourceKind::CloudFormation))
        && previous.update_release_id != release.id
        && release
            .stacks
            .get(&req.platform)
            .and_then(|stack| serde_json::to_value(stack).ok())
            .is_some_and(|stack| {
                alien_cli_common::setup_fingerprint::setup_fingerprint(&stack, &req.setup_target)
                    == (req.setup_fingerprint.clone(), req.setup_fingerprint_version)
            })
}

/// The previous setup `req` returns to: the rollback of a setup update whose setup was already
/// imported, whether its apply has not started, is in flight or has finished.
///
/// Accepted only for exactly the recorded previous setup (target, fingerprint and version), never
/// for the update's own artifact, only while the deployment still runs the release from before
/// the update or the one the update was registered with, and only when the row's lane is one of
/// those two setups, so any other setup change since the update (which replaces or clears the
/// record) refuses it. The request must also deliver exactly the previous prepared stack's
/// setup-owned resources.
pub fn previous_setup_to_restore<'a>(
    existing: &'a DeploymentRecord,
    req: &StackImportRequest,
) -> Option<&'a alien_core::PreviousSetup> {
    previous_setup_restore_check(existing, req).ok()
}

/// Like [`previous_setup_to_restore`], but names the first condition that failed.
///
/// Callers log the name when a fresh, unrestored previous setup exists and no restore is taken,
/// which is otherwise silent.
pub fn previous_setup_restore_check<'a>(
    existing: &'a DeploymentRecord,
    req: &StackImportRequest,
) -> Result<&'a alien_core::PreviousSetup, &'static str> {
    let previous = existing
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.previous_setup.as_ref())
        .ok_or("no_previous_setup")?;
    let version = req.setup_fingerprint_version;
    let row_fingerprint = existing
        .setup_fingerprint
        .as_deref()
        .ok_or("row_has_no_setup_fingerprint")?;
    let current_release = existing
        .current_release_id
        .as_deref()
        .ok_or("row_has_no_current_release")?;
    // Without the release it ran, a restore would pair the previous stack with the update's
    // release, so it is refused. A stack rollback finishes within the control plane's registration
    // window; after that the record is stale.
    let restore_release = previous
        .restore_release_id()
        .ok_or("previous_setup_has_no_release_id")?;
    previous_setup_is_fresh(previous)
        .then_some(())
        .ok_or("previous_setup_not_fresh")?;
    (!previous.restored)
        .then_some(())
        .ok_or("previous_setup_already_restored")?;
    if req.setup_target != previous.setup_target {
        return Err("request_setup_target_differs");
    }
    if req.setup_fingerprint != previous.setup_fingerprint {
        return Err("request_fingerprint_is_not_previous_setup");
    }
    if version != previous.setup_fingerprint_version {
        return Err("request_fingerprint_version_differs");
    }
    if req.setup_fingerprint == previous.update_setup_fingerprint {
        return Err("request_is_the_update_setup");
    }
    if existing.setup_target.as_deref() != Some(previous.setup_target.as_str()) {
        return Err("row_setup_target_differs");
    }
    if existing.setup_fingerprint_version != Some(version) {
        return Err("row_fingerprint_version_differs");
    }
    if row_fingerprint != previous.setup_fingerprint
        && row_fingerprint != previous.update_setup_fingerprint
    {
        return Err("row_fingerprint_is_neither_previous_nor_update_setup");
    }
    if current_release != previous.update_release_id && restore_release != current_release {
        return Err("current_release_is_neither_previous_nor_update_release");
    }
    if validate_import_handoff(req, &previous.prepared_stack).is_err() {
        return Err("request_resources_differ_from_previous_prepared_stack");
    }
    Ok(previous)
}

/// Logs why a fresh, unrestored previous setup was not restored by `req`.
pub fn log_previous_setup_not_restored(existing: &DeploymentRecord, req: &StackImportRequest) {
    let Some(previous) = existing
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.previous_setup.as_ref())
    else {
        tracing::info!(
            deployment_id = %existing.id,
            clause = "no_previous_setup",
            "No previous setup is recorded for this registration to restore"
        );
        return;
    };
    let age_seconds = (chrono::Utc::now() - previous.recorded_at).num_seconds();
    if !previous_setup_is_fresh(previous) || previous.restored {
        tracing::info!(
            deployment_id = %existing.id,
            clause = if previous.restored { "previous_setup_already_restored" } else { "previous_setup_not_fresh" },
            age_seconds,
            window_seconds = PREVIOUS_SETUP_WINDOW.num_seconds(),
            previous_release_id = previous.release_id.as_deref(),
            "A recorded previous setup exists but cannot be restored"
        );
        return;
    }
    match previous_setup_restore_check(existing, req) {
        Err(clause) => tracing::info!(
            deployment_id = %existing.id,
            clause,
            age_seconds,
            previous_release_id = previous.release_id.as_deref(),
            current_release_id = existing.current_release_id.as_deref(),
            "A recorded previous setup exists but this registration does not restore it"
        ),
        Ok(_) => tracing::info!(
            deployment_id = %existing.id,
            age_seconds,
            "A recorded previous setup passes the restore check for this registration"
        ),
    }
}

/// A registration of the setup this deployment replaced, which is not a valid rollback.
///
/// The record is fresh and unused, the row is on another setup, and the registration names the
/// recorded previous one. Taking it as a plain registration would put the old setup under the
/// newer release. Refused instead; recovery is `continue-update-rollback` with the registration
/// skipped, then registering again (the CloudFormation setup update runbook).
///
/// Narrow on purpose: a registration of any other fingerprint, or of the row's own setup (a
/// generator revision bump, a repair rerun at the same release), is unaffected.
fn registers_replaced_setup(existing: &DeploymentRecord, req: &StackImportRequest) -> bool {
    let Some(previous) = existing
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.previous_setup.as_ref())
    else {
        return false;
    };
    previous_setup_is_fresh(previous)
        && !previous.restored
        && req.setup_target == previous.setup_target
        && req.setup_fingerprint == previous.setup_fingerprint
        && req.setup_fingerprint_version == previous.setup_fingerprint_version
        && existing.setup_fingerprint.as_deref() != Some(req.setup_fingerprint.as_str())
        && previous_setup_to_restore(existing, req).is_none()
}

/// The refusal's text, with the recovery for the source that registered.
fn replaced_setup_refusal(source: Option<alien_core::ImportSourceKind>) -> String {
    let recovery = match source {
        Some(alien_core::ImportSourceKind::Terraform) => {
            "Run the Terraform apply again once the release settles or the previous setup's window has passed."
        }
        Some(alien_core::ImportSourceKind::CloudFormation) => {
            "Continue the stack's rollback with the registration skipped, then register the stack again."
        }
        _ => {
            "For CloudFormation, continue the stack's rollback with the registration skipped, then register the stack again. For Terraform, run the apply again once the release settles or the previous setup's window has passed."
        }
    };
    format!(
        "This stack registered a setup that the deployment has replaced, and the rollback cannot return to it from the deployment's current state. {recovery}"
    )
}

/// The replaced setup's registration that is refused: not a valid restore and not the rollback to
/// the installed setup, which main accepts without a recorded previous setup.
fn refuses_replaced_setup(existing: &DeploymentRecord, req: &StackImportRequest) -> bool {
    registers_replaced_setup(existing, req) && !is_rollback_to_installed_setup(existing, req)
}

/// How long a recorded previous setup stays usable for a rollback.
///
/// Longest a CloudFormation rollback can still be registering after the update's setup was
/// imported: the control plane's registration window (`serviceTimeoutSeconds`, 3300s by default)
/// with room to spare.
///
/// Accepted limit: a stack whose later resources take longer than this between the registration
/// and the rollback falls back to the old refusal. Its recovery is `continue-update-rollback`
/// with the registration skipped (see the CloudFormation setup update runbook).
const PREVIOUS_SETUP_WINDOW: chrono::Duration = chrono::Duration::hours(2);

fn previous_setup_is_fresh(previous: &alien_core::PreviousSetup) -> bool {
    chrono::Utc::now() - previous.recorded_at <= PREVIOUS_SETUP_WINDOW
}

/// Hash of what a registration asks for, so a resend of the request the restore accepted is told
/// from a fresh registration that changes inputs or settings. Values are hashed, never stored.
fn restore_request_digest(
    req: &StackImportRequest,
    inputs: &[alien_core::StackInputDefinition],
) -> String {
    // Secret and generated inputs are left out, so no hash of a secret value is stored.
    let input_values: std::collections::BTreeMap<_, _> = req
        .input_values
        .iter()
        .filter(|(id, _)| {
            inputs
                .iter()
                .find(|input| input.id == **id)
                .is_none_or(|input| {
                    input.kind != alien_core::StackInputKind::Secret && !input.is_generated()
                })
        })
        .collect();
    let request = serde_json::json!({
        "setupTarget": req.setup_target,
        "setupFingerprint": req.setup_fingerprint,
        "setupFingerprintVersion": req.setup_fingerprint_version,
        "releaseId": req.release_id,
        "inputValues": input_values,
        "stackSettings": req.stack_settings,
    });
    format!("{:x}", Sha256::digest(canonical_json(&request).as_bytes()))
}

/// Whether `req` is the registration of the setup the deployment was returned to, which is still
/// what it runs: the same setup artifact, the release it ran, no update pending, and exactly the
/// setup-owned resources of its prepared stack. Only within the same window as the restore.
fn restored_setup_registered_again(existing: &DeploymentRecord, req: &StackImportRequest) -> bool {
    let Some(metadata) = existing.runtime_metadata.as_ref() else {
        return false;
    };
    let Some(previous) = metadata.previous_setup.as_ref().filter(|p| p.restored) else {
        return false;
    };
    metadata.setup_update_authorization.is_none()
        && previous_setup_is_fresh(previous)
        && req.setup_target == previous.setup_target
        && req.setup_fingerprint == previous.setup_fingerprint
        && req.setup_fingerprint_version == previous.setup_fingerprint_version
        && existing.setup_target.as_deref() == Some(previous.setup_target.as_str())
        && existing.setup_fingerprint.as_deref() == Some(previous.setup_fingerprint.as_str())
        && existing.setup_fingerprint_version == Some(previous.setup_fingerprint_version)
        && existing.current_release_id.as_deref() == previous.restore_release_id()
        && previous.restored_request_digest.as_deref()
            == Some(restore_request_digest(req, &previous.prepared_stack.inputs).as_str())
        && metadata
            .prepared_stack
            .as_ref()
            .is_some_and(|stack| validate_import_handoff(req, stack).is_ok())
}

/// Whether the deployment holds the update's setup: its authorization was consumed by an apply,
/// or the update's setup-owned resources were imported into the stack state.
///
/// A still-pending update whose setup was never imported leaves the installed setup's resources
/// in place, so a rollback registration changes nothing and keeps the pending update offered.
fn update_setup_was_imported(
    existing: &DeploymentRecord,
    previous: &alien_core::PreviousSetup,
) -> bool {
    let pending = existing
        .runtime_metadata
        .as_ref()
        .is_some_and(|metadata| metadata.setup_update_authorization.is_some());
    if !pending || previous.frozen_state_unchanged {
        // An update that changed no setup resource's configuration (only permissions or a live
        // resource's setup) leaves nothing in the stack state to tell, so it was recorded.
        return true;
    }
    let Some(stack_state) = existing.stack_state.as_ref() else {
        return false;
    };
    frozen_configs(stack_state) != previous_frozen_configs(&previous.frozen_resources)
}

/// Only what the import writes: the setup-owned resource ids and their configuration. Status,
/// outputs and internal state change with every refresh and heartbeat.
fn frozen_configs(stack_state: &StackState) -> BTreeMap<String, Option<serde_json::Value>> {
    stack_state
        .resources
        .iter()
        .filter(|(_, resource)| resource.lifecycle == Some(ResourceLifecycle::Frozen))
        .map(|(id, resource)| {
            (
                id.clone(),
                serde_json::to_value(resource)
                    .ok()
                    .and_then(|value| value.get("config").cloned()),
            )
        })
        .collect()
}

fn previous_frozen_configs(
    frozen_resources: &BTreeMap<String, serde_json::Value>,
) -> BTreeMap<String, Option<serde_json::Value>> {
    frozen_resources
        .iter()
        .map(|(id, value)| (id.clone(), value.get("config").cloned()))
        .collect()
}

/// The runtime metadata and stack state of a deployment returned to its previous setup. Live
/// resource state stays as it is; the previous setup's frozen resources replace the update's,
/// except for what a resource's importer keeps of the controller's own record.
fn restore_previous_setup(
    importers: &alien_infra::ImporterRegistry,
    req: &StackImportRequest,
    existing: &DeploymentRecord,
    previous: &alien_core::PreviousSetup,
    request_digest: String,
) -> crate::error::Result<(RuntimeMetadata, StackState)> {
    let mut metadata = existing.runtime_metadata.clone().unwrap_or_default();
    metadata.prepared_stack = Some(previous.prepared_stack.clone());
    metadata.persisted_gate_answers = previous.persisted_gate_answers.clone();
    metadata.pending_prepared_stack = None;
    metadata.pending_prepared_release_id = None;
    metadata.setup_update_authorization = None;
    // Kept, marked, so the same registration sent again is recognised.
    metadata.previous_setup = Some(alien_core::PreviousSetup {
        restored: true,
        restored_request_digest: Some(request_digest),
        ..previous.clone()
    });
    let mut stack_state = existing.stack_state.clone().ok_or_else(|| {
        AlienError::new(ErrorData::ImportedDeploymentConflict {
            reason: format!("Imported deployment '{}' has no stack state", existing.id),
        })
    })?;
    let mut restored = BTreeMap::new();
    for (id, value) in &previous.frozen_resources {
        let resource: StackResourceState = serde_json::from_value(value.clone()).map_err(|error| {
            AlienError::new(ErrorData::InternalError {
                message: format!("Recorded setup resource '{id}' is unreadable: {error}"),
            })
        })?;
        restored.insert(id.clone(), resource);
    }
    for (id, current) in &stack_state.resources {
        if current.lifecycle != Some(ResourceLifecycle::Frozen) {
            continue;
        }
        let resource_type = current.config.resource_type();
        let platform = current
            .controller_platform
            .unwrap_or_else(|| import_platform_for_resource(importers, req, &resource_type));
        let Some(importer) = importers.importer(&resource_type, platform) else {
            continue;
        };
        // A copy of another type is another resource: this one was added by the update.
        let same_type = restored
            .get(id)
            .is_some_and(|copy| copy.config.resource_type() == resource_type);
        let copy = if same_type { restored.remove(id) } else { None };
        let returned = importer
            .return_to_previous_setup(current.clone(), copy)
            .map_err(|error| {
                AlienError::new(ErrorData::ImportedDeploymentConflict {
                    reason: format!(
                        "Imported deployment '{}' cannot return to the setup before its last \
                         update because of resource '{id}': {}. Nothing was changed",
                        existing.id, error.message
                    ),
                })
            })?;
        if let Some(returned) = returned {
            restored.insert(id.clone(), returned);
        }
    }
    stack_state
        .resources
        .retain(|_, resource| resource.lifecycle != Some(ResourceLifecycle::Frozen));
    stack_state.resources.extend(restored);
    Ok((metadata, stack_state))
}

/// What a setup update over `existing` keeps so its rollback can return to the setup before it.
fn previous_setup_before_update(
    existing: &DeploymentRecord,
    baseline: &Stack,
    update_stack: &Stack,
    imported_state: &StackState,
    release_id: &str,
    req: &StackImportRequest,
    persisted_gate_answers: alien_core::GateAnswers,
) -> Option<alien_core::PreviousSetup> {
    let frozen_resources = existing
        .stack_state
        .as_ref()?
        .resources
        .iter()
        .filter(|(_, resource)| resource.lifecycle == Some(ResourceLifecycle::Frozen))
        .map(|(id, resource)| Some((id.clone(), serde_json::to_value(resource).ok()?)))
        .collect::<Option<_>>()?;
    let frozen_state_unchanged =
        frozen_configs(imported_state) == previous_frozen_configs(&frozen_resources);
    Some(alien_core::PreviousSetup {
        setup_target: existing.setup_target.clone()?,
        setup_fingerprint: existing.setup_fingerprint.clone()?,
        setup_fingerprint_version: existing.setup_fingerprint_version?,
        release_id: existing.current_release_id.clone(),
        running_release_id: None,
        setup_release_id: None,
        update_release_id: release_id.to_string(),
        update_setup_fingerprint: req.setup_fingerprint.clone(),
        update_prepared_stack: Some(Box::new(update_stack.clone())),
        prepared_stack: baseline.clone(),
        frozen_resources,
        persisted_gate_answers,
        recorded_at: chrono::Utc::now(),
        restored: false,
        restored_request_digest: None,
        frozen_state_unchanged,
    })
}

/// The deployment's input values after a rollback: the current ones, with the non-secret inputs the
/// rollback delivers taken from it, and the inputs that gate a
/// setup resource returned to the previous setup's recorded answers, which the reconcile holds
/// them against. Nothing else about the inputs is stored in the previous setup, so no secret
/// or generated value is copied into the deployment record's metadata.
fn restored_input_values(
    existing: &DeploymentRecord,
    previous: &alien_core::PreviousSetup,
    req: &StackImportRequest,
    group_values: &std::collections::HashMap<String, serde_json::Value>,
) -> Result<
    std::collections::HashMap<String, serde_json::Value>,
    alien_error::AlienError<alien_core::ErrorData>,
> {
    // The same checks the normal import runs, against the previous setup's stack: inputs whose
    // condition is unmet are dropped; type, enum and required are enforced.
    // Answers the group holds count as on the normal import.
    let inputs = &previous.prepared_stack.inputs;
    let mut resolved = group_values.clone();
    resolved.extend(req.input_values.clone());
    let mut delivered = req.input_values.clone();
    delivered.retain(|id, _| {
        inputs
            .iter()
            .find(|input| input.id == *id)
            .is_none_or(|input| {
                input.when.is_none() || input.applies(inputs, &resolved, req.platform)
            })
    });
    alien_core::validate_stack_import_input_values(inputs, &resolved, req.platform)?;
    // The controller answers the group supplied are kept, as the normal import keeps them.
    for condition in inputs.iter().filter_map(|input| input.when.as_ref()) {
        if let Some(value) = resolved.get(&condition.input) {
            delivered
                .entry(condition.input.clone())
                .or_insert_with(|| value.clone());
        }
    }
    let req_values = delivered;
    let mut values: std::collections::HashMap<_, _> = existing
        .input_values
        .iter()
        .map(|(id, value)| (id.clone(), value.clone()))
        .collect();
    for input in &previous.prepared_stack.inputs {
        if input.kind == alien_core::StackInputKind::Secret || input.is_generated() {
            continue;
        }
        // The inputs the stack carries come back as the rollback delivers them, so a parameter the
        // update changed returns to the previous value; gate inputs follow the recorded answers.
        if let Some(value) = req_values.get(&input.id) {
            values.insert(input.id.clone(), value.clone());
        }
        if let Some(answer) = previous.persisted_gate_answers.get(&input.id) {
            values.insert(input.id.clone(), serde_json::Value::Bool(*answer));
        }
    }
    Ok(values)
}

fn is_update_or_provisioning_status(status: &str) -> bool {
    matches!(
        status,
        "update-pending"
            | "updating"
            | "initial-setup"
            | "provisioning"
            | "waiting-for-machines"
            | "waiting-for-secrets"
    )
}

const INSTALLED_SETUP_FINGERPRINT: &str = "installedSetupFingerprint";
const INSTALLED_SETUP_FINGERPRINT_VERSION: &str = "installedSetupFingerprintVersion";

/// Remembers which setup artifact the installation is running while an update is pending.
///
/// Registering an update replaces the deployment's recorded setup lane with the update's, so the
/// installed artifact would otherwise be lost, and a rollback could not be told from a corrected
/// update. The first update records the lane the deployment had; a later update registered while
/// one is already pending keeps it.
fn record_installed_setup_lane(
    existing: &DeploymentRecord,
    runtime_metadata: &RuntimeMetadata,
    setup_metadata: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    let mut metadata = match setup_metadata {
        Some(serde_json::Value::Object(metadata)) => metadata,
        Some(other) => return Some(other),
        None => serde_json::Map::new(),
    };
    let pending_before = existing
        .runtime_metadata
        .as_ref()
        .is_some_and(|metadata| metadata.setup_update_authorization.is_some());
    if runtime_metadata.setup_update_authorization.is_none() {
        metadata.remove(INSTALLED_SETUP_FINGERPRINT);
        metadata.remove(INSTALLED_SETUP_FINGERPRINT_VERSION);
    } else if !pending_before {
        // No update was pending, so the recorded lane is the installed one. A pending update
        // registered before this was recorded keeps none, and has no rollback shortcut.
        metadata.remove(INSTALLED_SETUP_FINGERPRINT);
        metadata.remove(INSTALLED_SETUP_FINGERPRINT_VERSION);
        if let (Some(fingerprint), Some(version)) = (
            existing.setup_fingerprint.as_ref(),
            existing.setup_fingerprint_version,
        ) {
            metadata.insert(
                INSTALLED_SETUP_FINGERPRINT.into(),
                fingerprint.clone().into(),
            );
            metadata.insert(INSTALLED_SETUP_FINGERPRINT_VERSION.into(), version.into());
        }
    }
    (!metadata.is_empty()).then_some(serde_json::Value::Object(metadata))
}

/// The setup artifact the installation runs while an update is pending.
///
/// A store that replaces the recorded lane when it registers an update (standalone) keeps the
/// installed one in the metadata keys. A store that records the lane only when the update is
/// applied (the platform's) still holds the installed artifact on the row; that is the installed
/// lane exactly while an authorization is pending and the row's lane is not the update's own.
fn installed_setup_lane(existing: &DeploymentRecord) -> Option<(&str, u64)> {
    if let Some(metadata) = existing.setup_metadata.as_ref() {
        if let (Some(fingerprint), Some(version)) = (
            metadata
                .get(INSTALLED_SETUP_FINGERPRINT)
                .and_then(|v| v.as_str()),
            metadata
                .get(INSTALLED_SETUP_FINGERPRINT_VERSION)
                .and_then(|v| v.as_u64()),
        ) {
            return Some((fingerprint, version));
        }
    }
    let authorization = existing
        .runtime_metadata
        .as_ref()?
        .setup_update_authorization
        .as_ref()?;
    let fingerprint = existing.setup_fingerprint.as_deref()?;
    (fingerprint != authorization.setup_fingerprint)
        .then_some((fingerprint, u64::from(existing.setup_fingerprint_version?)))
}

fn setup_contract_lane_matches(existing: &DeploymentRecord, req: &StackImportRequest) -> bool {
    existing.setup_target.as_deref() == Some(req.setup_target.as_str())
        && existing.setup_fingerprint_version == Some(req.setup_fingerprint_version)
}

const SETUP_REGISTRATION_OPERATION_ID: &str = "setupRegistrationOperationId";
const SETUP_REGISTRATION_IMPORT_HASH: &str = "setupRegistrationImportHash";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupRegistrationReplay {
    Exact,
    Conflict,
    None,
}

fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Array(values) => {
            let values = values
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",");
            format!("[{values}]")
        }
        serde_json::Value::Object(values) => {
            let mut entries = values.iter().collect::<Vec<_>>();
            entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
            let entries = entries
                .into_iter()
                .map(|(key, value)| {
                    format!(
                        "{}:{}",
                        serde_json::Value::String(key.clone()),
                        canonical_json(value)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{entries}}}")
        }
        scalar => scalar.to_string(),
    }
}

fn setup_metadata_for_persistence(
    req: &StackImportRequest,
) -> Result<Option<serde_json::Value>, AlienError<ErrorData>> {
    let Some(serde_json::Value::Object(mut metadata)) = req.setup_metadata.clone() else {
        return Ok(req.setup_metadata.clone());
    };
    let Some(serde_json::Value::String(operation_id)) =
        metadata.get(SETUP_REGISTRATION_OPERATION_ID)
    else {
        return Ok(Some(serde_json::Value::Object(metadata)));
    };
    if operation_id.is_empty() {
        return Ok(Some(serde_json::Value::Object(metadata)));
    }

    metadata.remove(SETUP_REGISTRATION_IMPORT_HASH);
    let mut request = req.clone();
    request.deployment_group_token.clear();
    request.setup_metadata = Some(serde_json::Value::Object(metadata.clone()));
    let request = serde_json::to_value(request).map_err(|error| {
        AlienError::new(ErrorData::BadRequest {
            reason: format!("Failed to fingerprint stack import payload: {error}"),
        })
    })?;
    let hash = format!("{:x}", Sha256::digest(canonical_json(&request).as_bytes()));
    metadata.insert(
        SETUP_REGISTRATION_IMPORT_HASH.to_string(),
        serde_json::Value::String(hash),
    );
    Ok(Some(serde_json::Value::Object(metadata)))
}

fn setup_registration_replay(
    existing_metadata: &Option<serde_json::Value>,
    incoming_metadata: &Option<serde_json::Value>,
) -> SetupRegistrationReplay {
    let (Some(existing), Some(incoming)) = (
        existing_metadata
            .as_ref()
            .and_then(serde_json::Value::as_object),
        incoming_metadata
            .as_ref()
            .and_then(serde_json::Value::as_object),
    ) else {
        return SetupRegistrationReplay::None;
    };
    let Some(operation_id) = existing
        .get(SETUP_REGISTRATION_OPERATION_ID)
        .and_then(serde_json::Value::as_str)
    else {
        return SetupRegistrationReplay::None;
    };
    if incoming
        .get(SETUP_REGISTRATION_OPERATION_ID)
        .and_then(serde_json::Value::as_str)
        != Some(operation_id)
    {
        return SetupRegistrationReplay::None;
    }

    if existing.get(SETUP_REGISTRATION_IMPORT_HASH) == incoming.get(SETUP_REGISTRATION_IMPORT_HASH)
    {
        SetupRegistrationReplay::Exact
    } else {
        SetupRegistrationReplay::Conflict
    }
}

fn merge_setup_metadata(
    existing: &Option<serde_json::Value>,
    incoming: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    match (existing, incoming) {
        (Some(serde_json::Value::Object(existing)), Some(serde_json::Value::Object(incoming))) => {
            let mut merged = existing.clone();
            merged.extend(incoming);
            Some(serde_json::Value::Object(merged))
        }
        (_, Some(incoming)) => Some(incoming),
        (existing, None) => existing.clone(),
    }
}

/// The registration is the installed setup and release while the deployment is applying an
/// update or provisioning, with no setup update authorized.
fn is_installed_setup_registered_while_reconciling(
    existing: &DeploymentRecord,
    release_id: &str,
    req: &StackImportRequest,
) -> bool {
    existing.setup_target.as_deref() == Some(req.setup_target.as_str())
        && existing.setup_fingerprint.as_deref() == Some(req.setup_fingerprint.as_str())
        && existing.setup_fingerprint_version == Some(req.setup_fingerprint_version)
        && existing.current_release_id.as_deref() == Some(release_id)
        && existing
            .runtime_metadata
            .as_ref()
            .is_some_and(|metadata| metadata.setup_update_authorization.is_none())
        && is_update_or_provisioning_status(&existing.status)
}

fn can_accept_reimport(
    existing: &DeploymentRecord,
    imported_stack_state: &StackState,
    release_id: &str,
    req: &StackImportRequest,
) -> bool {
    is_stable_setup_repair_state(&existing.status)
        || is_idempotent_import(existing, imported_stack_state, release_id, req)
}

fn is_idempotent_import(
    existing: &DeploymentRecord,
    imported_stack_state: &StackState,
    release_id: &str,
    req: &StackImportRequest,
) -> bool {
    existing
        .desired_release_id
        .as_deref()
        .or(existing.current_release_id.as_deref())
        == Some(release_id)
        && existing.setup_target.as_deref() == Some(req.setup_target.as_str())
        && existing.setup_fingerprint.as_deref() == Some(req.setup_fingerprint.as_str())
        && existing.setup_fingerprint_version == Some(req.setup_fingerprint_version)
        && existing.stack_settings.as_ref() == Some(&req.stack_settings)
        && existing.environment_info.as_ref() == infer_import_environment_info(req).as_ref()
        && existing.input_values == req.input_values
        && imported_resources_are_unchanged(existing, imported_stack_state)
}

fn is_pending_setup_reservation(existing: &DeploymentRecord, release_id: &str) -> bool {
    existing.status == "pending"
        && existing.current_release_id.is_none()
        && existing
            .setup_metadata
            .as_ref()
            .and_then(|metadata| metadata.get("setupReservation"))
            .and_then(|reservation| reservation.get("releaseId"))
            .and_then(serde_json::Value::as_str)
            == Some(release_id)
}

pub(super) fn can_reconcile_after_import(existing: &DeploymentRecord) -> bool {
    is_stable_setup_repair_state(&existing.status)
}

/// Setup may be rerun after a completed deployment or a terminal failure.
///
/// These states have no active execution to race. In particular, the initial
/// failure states must remain repairable: setup owns the frozen resources and
/// is the only actor that can correct them before provisioning resumes. Active
/// and deletion states deliberately remain excluded.
fn is_stable_setup_repair_state(status: &str) -> bool {
    matches!(
        status,
        "preflights-failed"
            | "initial-setup-failed"
            | "provisioning-failed"
            | "running"
            | "update-failed"
            | "refresh-failed"
    )
}

fn initial_import_status(prepared_stack: &Stack, stack_state: &StackState) -> String {
    let has_pending_setup = prepared_stack
        .resources()
        .filter(|(_, entry)| entry.lifecycle == ResourceLifecycle::Frozen)
        .any(|(resource_id, _)| {
            stack_state
                .resources
                .get(resource_id)
                .is_none_or(|resource| resource.status != ResourceStatus::Running)
        });

    if has_pending_setup {
        deployment_status_string(DeploymentStatus::InitialSetup)
    } else {
        deployment_status_string(DeploymentStatus::Provisioning)
    }
}

fn deployment_status_string(status: DeploymentStatus) -> String {
    match status {
        DeploymentStatus::Pending => "pending",
        DeploymentStatus::PreflightsFailed => "preflights-failed",
        DeploymentStatus::InitialSetup => "initial-setup",
        DeploymentStatus::InitialSetupFailed => "initial-setup-failed",
        DeploymentStatus::Provisioning => "provisioning",
        DeploymentStatus::WaitingForMachines => "waiting-for-machines",
        DeploymentStatus::WaitingForSecrets => "waiting-for-secrets",
        DeploymentStatus::ProvisioningFailed => "provisioning-failed",
        DeploymentStatus::Running => "running",
        DeploymentStatus::RefreshFailed => "refresh-failed",
        DeploymentStatus::UpdatePending => "update-pending",
        DeploymentStatus::Updating => "updating",
        DeploymentStatus::UpdateFailed => "update-failed",
        DeploymentStatus::DeletePending => "delete-pending",
        DeploymentStatus::Deleting => "deleting",
        DeploymentStatus::DeleteFailed => "delete-failed",
        DeploymentStatus::TeardownRequired => "teardown-required",
        DeploymentStatus::TeardownFailed => "teardown-failed",
        DeploymentStatus::RetentionRequired => "retention-required",
        DeploymentStatus::Retained => "retained",
        DeploymentStatus::Deleted => "deleted",
        DeploymentStatus::Error => "error",
    }
    .to_string()
}

fn import_changes_deployment(
    existing: &DeploymentRecord,
    imported_stack_state: &StackState,
    environment_info: &Option<EnvironmentInfo>,
    runtime_metadata: &RuntimeMetadata,
    release_id: &str,
    req: &StackImportRequest,
) -> bool {
    existing.current_release_id.as_deref() != Some(release_id)
        || existing.setup_target.as_deref() != Some(req.setup_target.as_str())
        || existing.setup_fingerprint.as_deref() != Some(req.setup_fingerprint.as_str())
        || existing.setup_fingerprint_version != Some(req.setup_fingerprint_version)
        || existing.stack_settings.as_ref() != Some(&req.stack_settings)
        || existing.environment_info.as_ref() != environment_info.as_ref()
        || existing.runtime_metadata.as_ref() != Some(runtime_metadata)
        // An edited gate answer changes nothing else in the payload, but the
        // reconcile it schedules is what provisions or deprovisions the
        // gated resource.
        || existing.input_values != req.input_values
        || !imported_resources_are_unchanged(existing, imported_stack_state)
}

fn imported_resources_are_unchanged(
    existing: &DeploymentRecord,
    imported_stack_state: &StackState,
) -> bool {
    let Some(existing_stack_state) = existing.stack_state.as_ref() else {
        return false;
    };

    let existing_resource_ids = existing_stack_state
        .resources
        .iter()
        .filter(|(_, resource)| resource.lifecycle == Some(ResourceLifecycle::Frozen))
        .map(|(id, _)| id)
        .collect::<std::collections::HashSet<_>>();
    let imported_resource_ids = imported_stack_state
        .resources
        .iter()
        .filter(|(_, resource)| resource.lifecycle == Some(ResourceLifecycle::Frozen))
        .map(|(id, _)| id)
        .collect::<std::collections::HashSet<_>>();
    if existing_resource_ids != imported_resource_ids {
        return false;
    }

    imported_stack_state.resources.iter().all(|(id, imported)| {
        existing_stack_state
            .resources
            .get(id)
            .is_some_and(|existing| {
                serde_json::to_value(existing).ok() == serde_json::to_value(imported).ok()
            })
    })
}

fn import_runtime_metadata(
    stack: &Stack,
    persisted_gate_answers: alien_core::GateAnswers,
) -> RuntimeMetadata {
    RuntimeMetadata {
        prepared_stack: Some(stack.clone()),
        persisted_gate_answers,
        first_setup_machines_unselected: true,
        ..RuntimeMetadata::default()
    }
}

fn reimport_runtime_metadata(
    existing: &DeploymentRecord,
    prepared_stack: &Stack,
    imported_state: &StackState,
    release_id: &str,
    req: &StackImportRequest,
    imported_gate_answers: alien_core::GateAnswers,
) -> crate::error::Result<RuntimeMetadata> {
    let mut metadata = existing.runtime_metadata.clone().unwrap_or_default();
    let answers_before = metadata.persisted_gate_answers.clone();
    if metadata.automatic_setup {
        metadata
            .persisted_gate_answers
            .extend(imported_gate_answers);
    } else {
        metadata.initial_setup_authority = alien_core::InitialSetupAuthority::ImportedHandoff;
        // The route refused conflicting answers before calling this, so what
        // remains is bookkeeping: answers for inputs a new release introduces are
        // recorded, and a recorded decline becomes a yes when setup delivered the
        // resource. A recorded yes is never overwritten.
        for (input_id, imported_answer) in &imported_gate_answers {
            let recorded = metadata
                .persisted_gate_answers
                .entry(input_id.clone())
                .or_insert(*imported_answer);
            *recorded |= *imported_answer;
        }
    }
    let baseline_stack = metadata.prepared_stack.as_ref().ok_or_else(|| {
        AlienError::new(ErrorData::ImportedDeploymentConflict {
            reason: format!(
                "Imported deployment '{}' has no successful prepared stack; complete or repair its current deployment before rerunning setup",
                existing.id
            ),
        })
    })?;
    let setup_digest = |stack: &Stack| {
        if metadata.automatic_setup && req.base_platform.unwrap_or(req.platform) == Platform::Azure
        {
            alien_permissions::generators::azure_setup_owned::azure_setup_update_digest(stack)
                .context(ErrorData::InternalError {
                    message: "Could not compare the registered Azure setup".into(),
                })
        } else {
            Ok(stack.setup_update_digest())
        }
    };
    let baseline_frozen_digest = setup_digest(baseline_stack)?;
    let target_frozen_digest = setup_digest(prepared_stack)?;

    metadata.setup_update_authorization =
        (baseline_frozen_digest != target_frozen_digest).then(|| SetupUpdateAuthorization {
            nonce: uuid::Uuid::new_v4().to_string(),
            baseline_frozen_digest,
            target_frozen_digest,
            release_id: release_id.to_string(),
            setup_target: req.setup_target.clone(),
            setup_fingerprint: req.setup_fingerprint.clone(),
            setup_fingerprint_version: req.setup_fingerprint_version,
        });
    let pending_before = existing
        .runtime_metadata
        .as_ref()
        .is_some_and(|metadata| metadata.setup_update_authorization.is_some());
    metadata.previous_setup = if metadata.setup_update_authorization.is_none() {
        // The same artifact registered again keeps the record; any other registration is a new
        // step that replaces it, so only one step back is ever possible.
        existing
            .setup_fingerprint
            .as_deref()
            .is_some_and(|fingerprint| fingerprint == req.setup_fingerprint)
            .then(|| metadata.previous_setup.take())
            .flatten()
            .filter(previous_setup_is_fresh)
    } else if pending_before {
        let kept = metadata
            .previous_setup
            .take()
            .filter(previous_setup_is_fresh);
        match kept {
            Some(mut previous) => {
                // The pending update's setup was registered and imported, and a different setup
                // registers now: a stack rollback of this update returns to that setup, not to
                // the one before it. The record names it, with the stack it registered and the
                // release that is current now. The same artifact registering again (a resend) or
                // a pending setup that never reached the stack state keeps the older step.
                let chained = previous
                    .update_prepared_stack
                    .as_deref()
                    .cloned()
                    .filter(|_| {
                        req.setup_fingerprint != previous.update_setup_fingerprint
                            && update_setup_was_imported(existing, &previous)
                    });
                if let Some(pending_stack) = chained {
                    let update_setup_fingerprint = previous.update_setup_fingerprint.clone();
                    previous_setup_before_update(
                        existing,
                        &pending_stack,
                        prepared_stack,
                        imported_state,
                        release_id,
                        req,
                        answers_before,
                    )
                    .map(|mut replaced| {
                        replaced.setup_fingerprint = update_setup_fingerprint;
                        // The setup is the earlier update's, which never ran: its release is
                        // the one that update registered with. `release_id` stays the release
                        // the deployment runs, which a rollback returns to (and which a manager
                        // that predates `setup_release_id` reads).
                        replaced.setup_release_id = Some(previous.update_release_id.clone());
                        replaced
                    })
                } else {
                    // Keep the older step back, which returns to the setup the installation ran
                    // before the pending update.
                    previous.update_release_id = release_id.to_string();
                    previous.update_setup_fingerprint = req.setup_fingerprint.clone();
                    previous.update_prepared_stack = Some(Box::new(prepared_stack.clone()));
                    previous.frozen_state_unchanged = frozen_configs(imported_state)
                        == previous_frozen_configs(&previous.frozen_resources);
                    Some(previous)
                }
            }
            None => None,
        }
    } else {
        previous_setup_before_update(
            existing,
            baseline_stack,
            prepared_stack,
            imported_state,
            release_id,
            req,
            answers_before,
        )
    };
    Ok(metadata)
}

/// Drops a saved size whose container the release no longer has, as preparing an update does:
/// the size stays saved after the container is removed.
pub(super) fn drop_sizes_of_removed_containers(
    compute: &mut alien_core::ComputeSettings,
    stack: &Stack,
) {
    compute.containers.retain(|id, _| {
        stack.resources.get(id).is_some_and(|entry| {
            entry
                .config
                .downcast_ref::<alien_core::Container>()
                .is_some()
        })
    });
}

/// Refuses setup choices whose change would alter the management permissions setup installed.
///
/// Settings such as heartbeats remain fixed for an installation. Refusing a change inside
/// registration fails the setup run itself, so CloudFormation can roll back the change.
/// Both sides use the same source stack: a new release's explicitly installed permission
/// changes are instead covered by its exact setup-update authorization.
async fn refuse_management_permission_changes(
    source_stack: &Stack,
    installed_settings: &StackSettings,
    req: &StackImportRequest,
) -> crate::error::Result<()> {
    if installed_settings == &req.stack_settings {
        return Ok(());
    }
    let mut comparable = installed_settings.clone();
    if let Some(compute) = comparable.compute.as_mut() {
        drop_sizes_of_removed_containers(compute, source_stack);
    }
    let installed = prepare_import_stack(source_stack.clone(), req, &comparable).await?;
    let requested = prepare_import_stack(source_stack.clone(), req, &req.stack_settings).await?;
    let result = PermissionProfilesUnchangedCheck
        .check_exact(&installed, &requested)
        .context(ErrorData::InternalError {
            message: "Failed to compare management permissions for the requested setup settings"
                .to_string(),
        })?;
    if result.success {
        return Ok(());
    }
    Err(AlienError::new(ErrorData::BadRequest {
        reason: format!(
            "Changing {} after setup would change the management permissions setup installed ({}). \
             Keep the value chosen at setup, or create a new deployment.",
            changed_stack_settings(installed_settings, &req.stack_settings)?.join(", "),
            alien_preflights::escape_for_display(&result.errors.join("; ")),
        ),
    }))
}

/// Names of the top-level stack settings whose values differ.
fn changed_stack_settings(
    installed: &StackSettings,
    requested: &StackSettings,
) -> crate::error::Result<Vec<String>> {
    let as_value = |settings: &StackSettings| {
        serde_json::to_value(settings)
            .into_alien_error()
            .context(ErrorData::InternalError {
                message: "Failed to serialize stack settings".to_string(),
            })
    };
    let installed = as_value(installed)?;
    let requested = as_value(requested)?;
    let empty = serde_json::Map::new();
    let installed = installed.as_object().unwrap_or(&empty);
    let requested = requested.as_object().unwrap_or(&empty);
    let mut changed: Vec<String> = installed
        .keys()
        .chain(requested.keys())
        .filter(|key| installed.get(*key) != requested.get(*key))
        .cloned()
        .collect();
    changed.sort();
    changed.dedup();
    Ok(changed)
}

/// [`prepare_import_stack`] for the deployment being registered, on machines with room for its
/// daemons, judged by what the deployment has installed and by the deployer's answers.
///
/// A new install, or a changed choice, without that room is refused here: the first deployment
/// of an imported setup does not run those preflights.
async fn prepare_registered_stack(
    source_stack: Stack,
    req: &StackImportRequest,
    stack_settings: &StackSettings,
    existing: Option<&DeploymentRecord>,
) -> crate::error::Result<Stack> {
    let nothing_installed = StackState::new(req.platform);
    let deployment = DeploymentCompute {
        installed: existing
            .and_then(|existing| existing.stack_state.as_ref())
            .unwrap_or(&nothing_installed),
        input_values: &req.input_values,
        // With no prepared stack there are no workloads to compare, so no pool is exempt;
        // reimport refuses such a record anyway.
        registered: existing.and_then(|existing| {
            Some(RegisteredCompute {
                compute: existing
                    .stack_settings
                    .as_ref()
                    .and_then(|settings| settings.compute.as_ref()),
                input_values: &existing.input_values,
                prepared: existing
                    .runtime_metadata
                    .as_ref()?
                    .prepared_stack
                    .as_ref()?,
            })
        }),
    };
    prepare_import_stack_for(source_stack, req, stack_settings, Some(deployment)).await
}

async fn prepare_import_stack(
    source_stack: Stack,
    req: &StackImportRequest,
    stack_settings: &StackSettings,
) -> crate::error::Result<Stack> {
    prepare_import_stack_for(source_stack, req, stack_settings, None).await
}

async fn prepare_import_stack_for(
    source_stack: Stack,
    req: &StackImportRequest,
    stack_settings: &StackSettings,
    deployment: Option<DeploymentCompute<'_>>,
) -> crate::error::Result<Stack> {
    let imported_quota_activation = req
        .resources
        .iter()
        .any(|resource| resource.id == "enable-cloud-quotas");
    let stack_settings = &settings_with_imported_cluster_namespace(req, stack_settings)?;
    prepare_setup_stack(
        source_stack,
        &PrepareSetupStack {
            platform: req.platform,
            base_platform: req.base_platform,
            deployment_name: &req.deployment_name,
            management_config: req.management_config.as_ref(),
            imported_quota_activation,
            imported_management_identity: req.resources.iter().any(|resource| {
                resource.resource_type == alien_core::RemoteStackManagement::RESOURCE_TYPE
            }),
            deployment,
            predates_daemon_secrets_reader: req.setup_import_format_version
                < alien_core::import::DAEMON_SECRETS_READER_SETUP_IMPORT_FORMAT_VERSION
                && !req
                    .resources
                    .iter()
                    .any(|resource| resource.id == alien_core::SECRETS_VAULT_ID),
        },
        stack_settings,
    )
    .await
}

/// The Kubernetes namespace the setup installed into, when the registered settings name none.
///
/// A Terraform module registers `kubernetes.cluster.ownership` only; the namespace it chose is in
/// the imported `kubernetes` resource. The Operator's chart always runs the cluster in its Helm
/// release namespace, so a baseline prepared with the default namespace would read as a change
/// to the setup-owned cluster at the Operator's first update.
fn settings_with_imported_cluster_namespace(
    req: &StackImportRequest,
    settings: &StackSettings,
) -> crate::error::Result<StackSettings> {
    let mut settings = settings.clone();
    let Some(cluster) = settings
        .kubernetes
        .as_mut()
        .and_then(|kubernetes| kubernetes.cluster.as_mut())
        .filter(|cluster| cluster.namespace.is_none())
    else {
        return Ok(settings);
    };
    let Some(resource) = req
        .resources
        .iter()
        .find(|resource| resource.resource_type == alien_core::KubernetesCluster::RESOURCE_TYPE)
    else {
        return Ok(settings);
    };
    let namespace = match resource.import_data.get("namespace") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(namespace)) => Some(namespace.clone()),
        Some(_) => {
            return Err(ErrorData::bad_request(format!(
                "Invalid import data for the Kubernetes cluster '{}': 'namespace' must be a string",
                resource.id
            ))
            .into())
        }
    };
    cluster.namespace = namespace.filter(|namespace| !namespace.is_empty());
    Ok(settings)
}

/// The message of the innermost error in the chain. A wrapper such as "Mutation execution
/// failed" says nothing the installer can act on; the cause underneath names the setting (for
/// example a machine too small for a container).
fn root_cause_message<T>(error: &AlienError<T>) -> String
where
    T: alien_error::AlienErrorData + Clone + std::fmt::Debug + serde::Serialize,
{
    let mut message = error.message.as_str();
    let mut source = error.source.as_deref();
    while let Some(inner) = source {
        message = inner.message.as_str();
        source = inner.source.as_deref();
    }
    message.to_string()
}

/// What stack preparation reads from a setup registration or a chart report.
pub(super) struct PrepareSetupStack<'a> {
    pub platform: Platform,
    pub base_platform: Option<Platform>,
    pub deployment_name: &'a str,
    pub management_config: Option<&'a alien_core::ManagementConfig>,
    /// The setup delivered the optional quota API resource.
    pub imported_quota_activation: bool,
    /// The setup delivered the management identity (`RemoteStackManagement`).
    pub imported_management_identity: bool,
    /// The deployment whose pools need room for their daemons, when one is being registered.
    pub deployment: Option<DeploymentCompute<'a>>,
    /// The setup predates the secrets vault that carries the host daemons' secret reader
    /// (`DAEMON_SECRETS_READER_SETUP_IMPORT_FORMAT_VERSION`) and delivered no secrets vault.
    pub predates_daemon_secrets_reader: bool,
}

/// Derives the stack setup installs: the source stack after template
/// preflights and mutations.
pub(super) async fn prepare_setup_stack(
    source_stack: Stack,
    req: &PrepareSetupStack<'_>,
    stack_settings: &StackSettings,
) -> crate::error::Result<Stack> {
    let runner = alien_preflights::runner::PreflightRunner::new();
    let mutation_platform = req.platform;
    runner
        .run_template_preflights_on(
            &source_stack,
            mutation_platform,
            alien_preflights::ClusterCloud::of_deployment(req.base_platform),
        )
        .await
        .map_err(|err| {
            AlienError::new(ErrorData::BadRequest {
                reason: format!(
                    "Source stack failed setup import preflights: {}",
                    root_cause_message(&err)
                ),
            })
        })?;

    let mut stack_state = StackState::new(mutation_platform);
    // Only a Kubernetes existing cluster reads the delivered identity from the state (see
    // `operator_without_setup_identity`). Seeding it anywhere else would change unrelated
    // checks that read an empty state as a new install.
    let existing_kubernetes_cluster = mutation_platform == Platform::Kubernetes
        && stack_settings
            .kubernetes
            .as_ref()
            .and_then(|settings| settings.cluster.as_ref())
            .is_some_and(|cluster| {
                cluster.ownership == alien_core::KubernetesClusterOwnership::Existing
            });
    if req.imported_management_identity && existing_kubernetes_cluster {
        // Mutations read an installed management identity from the state, which a registration
        // does not have yet: the setup delivering it is what installs it.
        let identity = alien_core::Resource::new(
            alien_core::RemoteStackManagement::new("management".to_string()).build(),
        );
        let mut installed = alien_core::StackResourceState::new_pending(
            alien_core::RemoteStackManagement::RESOURCE_TYPE.to_string(),
            identity,
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        installed.status = alien_core::ResourceStatus::Running;
        stack_state
            .resources
            .insert("management".to_string(), installed);
    }
    let config = DeploymentConfig {
        management_external_id: None,
        image_registry: None,
        image_pull_secrets: Vec::new(),
        // Template preparation grants no access and does not select an
        // installation authorization namespace.
        gcp_federation_scope: None,
        stored_secret_input_ids: None,
        input_values: Default::default(),
        deployment_name: Some(req.deployment_name.to_string()),
        stack_settings: stack_settings.clone(),
        management_config: req.management_config.cloned(),
        environment_variables: EnvironmentVariablesSnapshot {
            variables: Vec::new(),
            hash: "empty".to_string(),
            created_at: "1970-01-01T00:00:00Z".to_string(),
        },
        allow_frozen_changes: false,
        setup_run: false,
        setup_run_id: None,
        deployment_id: None,
        compute_backend: None,
        external_bindings: ExternalBindings::default(),
        base_platform: req.base_platform,
        label_domain: None,
        observe_label_selector: None,
        observe_all_namespaces: false,
        public_endpoints: None,
        domain_metadata: None,
        monitoring: None,
        manager_url: None,
        runtime_identity_audience: None,
        deployment_token: None,
        native_image_host: None,
        volume_restores: Vec::new(),
        value_slots: Vec::new(),
        deletion_policy: Default::default(),
        release_statements: None,
        signed_config: None,
        installed_setup_marker: None,
    };

    let quota_activation_declared = source_stack.resources.contains_key("enable-cloud-quotas");
    let mut prepared = runner
        .apply_mutations_for(source_stack, &stack_state, &config, req.deployment)
        .await
        .map_err(|err| {
            AlienError::new(ErrorData::BadRequest {
                reason: format!(
                    "Failed to derive expected setup stack from import settings: {}",
                    root_cause_message(&err)
                ),
            })
        })?;
    // A package from before the host daemons' secret reader has no secrets vault when the stack
    // needs one only for that reader. Keep it absent: the install keeps its current secret
    // path until setup is rerun with a new package.
    if req.predates_daemon_secrets_reader
        && req.platform == Platform::Aws
        && alien_preflights::mutations::secrets_vault::secrets_vault_only_for_daemon_reader(
            &prepared,
            &stack_state,
            &config,
        )
    {
        prepared
            .resources
            .shift_remove(alien_core::SECRETS_VAULT_ID);
        if let alien_core::permissions::ManagementPermissions::Extend(profile) =
            &mut prepared.permissions.management
        {
            profile.0.shift_remove(alien_core::SECRETS_VAULT_ID);
        }
    }
    // Older setup artifacts never enabled the optional quota API. Keep it
    // absent, rather than fabricate imported Running state or ask a management
    // identity to perform setup. Disabled quota reads remain non-blocking.
    if req.base_platform.unwrap_or(req.platform) == Platform::Gcp
        && !quota_activation_declared
        && !req.imported_quota_activation
    {
        prepared.resources.shift_remove("enable-cloud-quotas");
    }
    Ok(prepared)
}

/// Imported resources name the cloud account when they hold ARNs or project
/// fields. A setup that records none of these (a Terraform setup record) sends
/// the account it was bound to as `accountId` in its setup metadata.
fn infer_import_environment_info(req: &StackImportRequest) -> Option<EnvironmentInfo> {
    let setup_account = || {
        req.setup_metadata
            .as_ref()
            .and_then(|metadata| string_field(metadata, "accountId"))
    };
    match req.base_platform.unwrap_or(req.platform) {
        Platform::Aws => infer_aws_account_id(req)
            .or_else(setup_account)
            .map(|account_id| {
                EnvironmentInfo::Aws(AwsEnvironmentInfo {
                    account_id,
                    region: req.region.clone(),
                })
            }),
        Platform::Gcp => infer_gcp_project_id(req)
            .or_else(setup_account)
            .map(|project_id| {
                EnvironmentInfo::Gcp(GcpEnvironmentInfo {
                    project_number: infer_gcp_project_number(req).unwrap_or_default(),
                    project_id,
                    region: req.region.clone(),
                })
            }),
        Platform::Azure => infer_azure_environment_info(req),
        _ => None,
    }
}

fn infer_gcp_project_id(req: &StackImportRequest) -> Option<String> {
    req.resources
        .iter()
        .find_map(|resource| string_field(&resource.import_data, "projectId"))
}

fn infer_gcp_project_number(req: &StackImportRequest) -> Option<String> {
    req.resources
        .iter()
        .find_map(|resource| string_field(&resource.import_data, "projectNumber"))
}

fn infer_azure_environment_info(req: &StackImportRequest) -> Option<EnvironmentInfo> {
    let subscription_id = req
        .resources
        .iter()
        .find_map(|resource| string_field(&resource.import_data, "subscriptionId"))?;
    let tenant_id = req
        .resources
        .iter()
        .find_map(|resource| string_field(&resource.import_data, "tenantId"))
        .unwrap_or_default();

    Some(EnvironmentInfo::Azure(AzureEnvironmentInfo {
        tenant_id,
        subscription_id,
        location: req.region.clone(),
    }))
}

fn infer_aws_account_id(req: &StackImportRequest) -> Option<String> {
    req.resources
        .iter()
        .find_map(|resource| string_field(&resource.import_data, "accountId"))
        .or_else(|| {
            req.resources
                .iter()
                .find_map(|resource| find_aws_account_id_in_value(&resource.import_data))
        })
}

fn string_field(value: &serde_json::Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn find_aws_account_id_in_value(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(value) => parse_aws_account_id_from_arn(value),
        serde_json::Value::Array(items) => items.iter().find_map(find_aws_account_id_in_value),
        serde_json::Value::Object(map) => map.values().find_map(find_aws_account_id_in_value),
        _ => None,
    }
}

fn parse_aws_account_id_from_arn(value: &str) -> Option<String> {
    let mut parts = value.split(':');
    if parts.next()? != "arn" {
        return None;
    }
    parts.next()?;
    parts.next()?;
    parts.next()?;
    let account_id = parts.next()?;
    if account_id.len() == 12 && account_id.chars().all(|ch| ch.is_ascii_digit()) {
        Some(account_id.to_string())
    } else {
        None
    }
}

/// Look up the stack for the runtime platform being imported. For managed
/// Kubernetes, `basePlatform` selects the setup cloud and importers, but the
/// release stack is still keyed by `kubernetes`.
pub(super) fn resolve_stack(
    release: &ReleaseRecord,
    platform: alien_core::Platform,
) -> crate::error::Result<&Stack> {
    release.stacks.get(&platform).ok_or_else(|| {
        AlienError::new(ErrorData::BadRequest {
            reason: format!(
                "Latest release '{}' does not contain a stack for platform '{}'",
                release.id, platform
            ),
        })
    })
}

/// Run every `ImportedResource` through the stack's [`alien_infra::ImporterRegistry`]
/// and assemble the resulting `(resource_id → StackResourceState)` map into
/// a [`StackState`]. Errors here are surfaced verbatim — they are typed
/// `ImportRegistrationMissing` / `JsonDeserializationFailed` so the caller
/// gets enough context to fix the setup artifact without log spelunking.
fn build_stack_state(
    importers: &alien_infra::ImporterRegistry,
    req: &StackImportRequest,
    stack: &Stack,
) -> crate::error::Result<StackState> {
    let mut resources: HashMap<String, StackResourceState> = HashMap::new();

    for imported in &req.resources {
        let import_platform = import_platform_for_resource(importers, req, &imported.resource_type);
        let entry = stack.resources.get(&imported.id).ok_or_else(|| {
            AlienError::new(ErrorData::BadRequest {
                reason: format!(
                    "Imported resource '{}' is not present in the active stack \
                     for platform '{}' — release the stack before importing it",
                    imported.id, import_platform
                ),
            })
        })?;
        let expected_type = entry.config.resource_type();
        if imported.resource_type != expected_type {
            return Err(ErrorData::bad_request(format!(
                "Imported resource '{}' has type '{}', but the setup artifact expects '{}'",
                imported.id, imported.resource_type, expected_type
            )));
        }

        // `ImporterRegistry::run` returns an `AlienError<alien_core::ErrorData>`
        // (the importer's typed error surface). The route's error type is
        // `AlienError<crate::error::ErrorData>`, which has a single
        // `BadRequest` variant for malformed request bodies — the registry
        // already produced a structured `code`/`message`, so we re-wrap it
        // by stringifying once rather than introducing a passthrough variant
        // on the manager's surface that would have to be kept in sync with
        // every importer-side error code.
        let mut resource_state = importers
            .run(
                &imported.resource_type,
                import_platform,
                imported.import_data.clone(),
                &ImportContext {
                    resource_id: &imported.id,
                    platform: import_platform,
                    region: &req.region,
                    stack_settings: &req.stack_settings,
                    management_config: req.management_config.as_ref(),
                    resource: entry,
                },
            )
            .map_err(|err| {
                AlienError::new(ErrorData::BadRequest {
                    reason: format!(
                        "Failed to import resource '{}' (type='{}', platform='{}'): {}",
                        imported.id, imported.resource_type, import_platform, err.message
                    ),
                })
            })?;
        resource_state.controller_platform = Some(import_platform);

        resources.insert(imported.id.clone(), resource_state);
    }

    let mut stack_state =
        StackState::with_resource_prefix(req.platform, req.resource_prefix.trim().to_string());
    stack_state.resources = resources;
    Ok(stack_state)
}

/// Remote access is bound to the authenticated record allocated before setup.
/// A resource prefix, display name, or identifier supplied by an import cannot
/// authorize access on behalf of a different installation.
fn validate_gcp_federation_handoff(
    req: &StackImportRequest,
    deployment_id: Option<&str>,
) -> crate::error::Result<()> {
    if req.base_platform.unwrap_or(req.platform) != Platform::Gcp {
        return Ok(());
    }
    for resource in &req.resources {
        if resource.resource_type != alien_core::RemoteStackManagement::RESOURCE_TYPE
            && resource.resource_type != alien_core::RemoteBindings::RESOURCE_TYPE
        {
            continue;
        }
        let deployment_id = deployment_id.ok_or_else(|| ErrorData::bad_request(
            "GCP remote access requires a deployment reserved before setup. Regenerate and rerun the setup artifact.",
        ))?;
        let access: alien_core::GcpFederationAccess = serde_json::from_value(
            resource
                .import_data
                .get("federation")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        )
        .map_err(|_| {
            ErrorData::bad_request(
                "GCP setup requires valid federation metadata. Regenerate and rerun setup.",
            )
        })?;
        alien_core::GcpFederationScope { deployment_id: deployment_id.to_string() }
            .validate_access(&access, &resource.resource_type)
            .map_err(|_| ErrorData::bad_request("GCP federation access does not match the registered deployment and purpose. Regenerate and rerun setup."))?;
    }
    Ok(())
}

fn validate_reserved_setup_management(
    req: &StackImportRequest,
    existing: &DeploymentRecord,
) -> crate::error::Result<()> {
    let Some(settings) = &existing.stack_settings else {
        return Ok(());
    };
    if settings.setup_management != req.stack_settings.setup_management {
        return Err(ErrorData::bad_request(format!(
            "This setup artifact was built for {} setup, but the deployment was prepared for {} setup. Regenerate the setup artifact for the requested setup management.",
            req.stack_settings.setup_management.as_str(),
            settings.setup_management.as_str(),
        )));
    }
    Ok(())
}

const REGENERATE_SETUP: &str = "Regenerate and rerun the setup artifact.";

const SETUP_OF_ANOTHER_RELEASE: &str = "This setup was made for another release than the one this deployment is set to. To use this setup, pin the deployment to the release the setup came with, wait until that release runs, then run the same setup again. To keep the deployment's release, run the setup that came with it. Nothing needs to be undone first.";

/// What to do about a setup whose resources don't match `release`, the one it was checked
/// against. `deployment` is the installed one whose own release is the one a setup is checked
/// against: when it receives another release's setup it needs a pin, since the same setup
/// generated again would be refused again. It is `None` for a setup that isn't checked against
/// the deployment's release (it names its own, or the newest counts), where a pin changes nothing.
fn import_handoff_advice(
    deployment: Option<&DeploymentRecord>,
    release: &crate::traits::ReleaseRecord,
    req: &StackImportRequest,
) -> &'static str {
    let set_to_release = deployment.is_some_and(|deployment| {
        deployment
            .desired_release_id
            .as_ref()
            .or(deployment.current_release_id.as_ref())
            == Some(&release.id)
    });
    let of_another_release = set_to_release
        && release
            .stacks
            .get(&req.platform)
            .and_then(|stack| serde_json::to_value(stack).ok())
            .is_some_and(|stack| {
                let (fingerprint, version) = alien_cli_common::setup_fingerprint::setup_fingerprint(
                    &stack,
                    &req.setup_target,
                );
                // Fingerprints of two versions can't be compared.
                version == req.setup_fingerprint_version && fingerprint != req.setup_fingerprint
            });
    if of_another_release {
        SETUP_OF_ANOTHER_RELEASE
    } else {
        REGENERATE_SETUP
    }
}

fn validate_import_handoff(req: &StackImportRequest, stack: &Stack) -> crate::error::Result<()> {
    check_import_handoff(req, stack, REGENERATE_SETUP)
}

/// Whether `req` delivers exactly the resources setup owns in `stack`. A refusal ends in
/// `advice`.
fn check_import_handoff(
    req: &StackImportRequest,
    stack: &Stack,
    advice: &str,
) -> crate::error::Result<()> {
    let delivered: std::collections::HashSet<&str> = req
        .resources
        .iter()
        .map(|resource| resource.id.as_str())
        .collect();
    if delivered.len() != req.resources.len() {
        return Err(ErrorData::bad_request(
            "Setup registration contains duplicate resource ids",
        ));
    }
    // The emission question, not the ownership one: whatever the generators render must appear
    // here, or a completed stack fails to register. A Live sandbox renders its build role and so
    // registers, even though its image belongs to a runtime controller.
    let expected: std::collections::HashSet<&str> = stack
        .resources()
        .filter(|(_, entry)| {
            alien_core::emits_package_scaffolding(
                entry,
                req.stack_settings.setup_management,
                alien_core::SetupTarget::new(req.platform, req.base_platform),
            )
        })
        .map(|(resource_id, _)| resource_id.as_str())
        .collect();

    let mut missing: Vec<&str> = expected.difference(&delivered).copied().collect();
    missing.sort_unstable();
    if !missing.is_empty() {
        return Err(ErrorData::bad_request(format!(
            "Setup registration is missing setup-owned resources: {}. {advice}",
            missing.join(", ")
        )));
    }

    let mut runtime_owned: Vec<&str> = delivered.difference(&expected).copied().collect();
    runtime_owned.sort_unstable();
    if !runtime_owned.is_empty() {
        return Err(ErrorData::bad_request(format!(
            "Setup registration includes resources that setup does not own for {} setup: {}. {advice}",
            req.stack_settings.setup_management.as_str(),
            runtime_owned.join(", ")
        )));
    }

    Ok(())
}

fn import_platform_for_resource(
    importers: &alien_infra::ImporterRegistry,
    req: &StackImportRequest,
    resource_type: &alien_core::ResourceType,
) -> Platform {
    if req.platform != Platform::Kubernetes {
        return req.base_platform.unwrap_or(req.platform);
    }

    if resource_type == &KubernetesCluster::RESOURCE_TYPE {
        return req.base_platform.unwrap_or(Platform::Kubernetes);
    }

    if let Some(base_platform) = req.base_platform {
        if importers.importer(resource_type, base_platform).is_some() {
            return base_platform;
        }
    }

    Platform::Kubernetes
}

#[cfg(test)]
mod setup_update_authorization_tests {
    use super::*;
    use alien_core::{Storage, Worker, WorkerCode};
    use chrono::Utc;

    fn request() -> StackImportRequest {
        StackImportRequest {
            setup_import_format_version: alien_core::import::CURRENT_SETUP_IMPORT_FORMAT_VERSION,
            deployment_group_token: String::new(),
            deployment_name: "deployment".to_string(),
            resource_prefix: "deployment".to_string(),
            source_kind: None,
            setup_metadata: None,
            release_id: Some("release".to_string()),
            platform: Platform::Aws,
            base_platform: None,
            region: "region".to_string(),
            setup_target: "target".to_string(),
            setup_fingerprint: "fingerprint".to_string(),
            setup_fingerprint_version: 1,
            stack_settings: Default::default(),
            management_config: None,
            input_values: HashMap::new(),
            accepts_short_lived_deployment_token: false,
            resources: vec![],
        }
    }

    fn digest_input(
        id: &str,
        kind: alien_core::StackInputKind,
    ) -> alien_core::StackInputDefinition {
        alien_core::StackInputDefinition {
            id: id.to_string(),
            kind,
            when: None,
            provided_by: vec![alien_core::StackInputProvider::Deployer],
            required: false,
            label: id.to_string(),
            description: id.to_string(),
            placeholder: None,
            default: None,
            generate: None,
            platforms: None,
            validation: None,
            env: vec![],
        }
    }

    #[test]
    fn restore_request_digest_ignores_secret_input_values() {
        let inputs = vec![
            digest_input("plain", alien_core::StackInputKind::String),
            digest_input("token", alien_core::StackInputKind::Secret),
        ];
        let mut with_secret = request();
        with_secret.input_values.insert("plain".into(), "a".into());
        with_secret
            .input_values
            .insert("token".into(), "s3cret".into());
        let mut without_secret = request();
        without_secret
            .input_values
            .insert("plain".into(), "a".into());
        assert_eq!(
            restore_request_digest(&with_secret, &inputs),
            restore_request_digest(&without_secret, &inputs)
        );
        let mut changed = request();
        changed.input_values.insert("plain".into(), "b".into());
        assert_ne!(
            restore_request_digest(&changed, &inputs),
            restore_request_digest(&without_secret, &inputs)
        );
    }

    #[test]
    fn verified_setup_authority_binds_exact_request_and_release() {
        let mut request = request();
        let now = Utc::now().timestamp_millis();
        let authority = VerifiedSetupImport {
            workspace_id: "default".into(),
            project_id: "default".into(),
            deployment_id: "dep_fixture".into(),
            release_id: "release".into(),
            binding_revision: 1,
            intent_digest: VerifiedSetupImport::request_digest(&request).unwrap(),
            verified_at: now,
            expires_at: now + 300_000,
        };
        assert!(authority.covers_request(&request));
        request.deployment_name = "other".into();
        assert!(!authority.covers_request(&request));
        request.deployment_name = "deployment".into();
        request.release_id = Some("other".into());
        assert!(!authority.covers_request(&request));
        request.release_id = Some("release".into());
        request.deployment_group_token = "unexpected-bearer".into();
        assert!(!authority.covers_request(&request));
        request.deployment_group_token.clear();
        assert!(authority.covers_request(&request));
        assert!(authority.subject().bearer_token.is_empty());
    }

    #[test]
    fn managed_postgres_import_cannot_use_a_legacy_envelope() {
        for version in [1, 2, 3] {
            let mut raw = serde_json::to_value(request()).unwrap();
            raw["setupImportFormatVersion"] = version.into();
            raw["resources"] = serde_json::json!([{
                "id": "db", "type": "postgres",
                "importData": {"managedPassword": true}
            }]);
            let parsed = parse_stack_import_request(raw);
            if version < 3 {
                assert!(matches!(
                    parsed.unwrap_err().error,
                    Some(ErrorData::IncompatibleSetupImport {
                        min_supported_version: 3,
                        ..
                    })
                ));
            } else {
                assert!(parsed.unwrap().resources[0].import_data["managedPassword"]
                    .as_bool()
                    .unwrap());
            }
        }
    }

    #[test]
    fn legacy_postgres_import_remains_readable_without_managed_flag() {
        for managed in [None, Some(false)] {
            let mut raw = serde_json::to_value(request()).unwrap();
            raw["resources"] = serde_json::json!([{
                "id": "db", "type": "postgres", "importData": {}
            }]);
            if let Some(flag) = managed {
                raw["resources"][0]["importData"]["managedPassword"] = flag.into();
            }
            assert_eq!(
                parse_stack_import_request(raw)
                    .unwrap()
                    .setup_import_format_version,
                1
            );
        }
    }

    #[test]
    fn future_setup_format_is_rejected_before_payload_deserialization() {
        let error = parse_stack_import_request(serde_json::json!({
            "setupImportFormatVersion": 5,
            "resources": "not a valid resource list"
        }))
        .unwrap_err();
        assert!(matches!(
            error.error,
            Some(ErrorData::IncompatibleSetupImport {
                found_version: 5,
                ..
            })
        ));
    }

    #[test]
    fn federation_import_is_bound_to_reserved_identity_and_access_purpose() {
        let mut req = request();
        req.platform = Platform::Gcp;
        let purpose = RemoteStackManagement::RESOURCE_TYPE;
        let scope = alien_core::GcpFederationScope {
            deployment_id: "dep_reserved".into(),
        };
        let access = alien_core::GcpFederationAccess {
            project_number: "123456789012".into(),
            pool_id: scope.pool_id(&purpose).unwrap(),
            provider_id: "manager".into(),
            service_account_email: "management@example.iam.gserviceaccount.com".into(),
            assertion_audience: scope.assertion_audience(&purpose).unwrap(),
            trust: alien_core::GcpFederationTrust {
                issuer: "https://accounts.google.com".into(),
                subject: "123456789012345678901".into(),
            },
        };
        req.resources.push(ImportedResource {
            id: "management".into(),
            resource_type: purpose,
            import_data: serde_json::json!({ "federation": access }),
        });
        validate_gcp_federation_handoff(&req, Some("dep_reserved")).unwrap();
        // User-visible names are mutable and carry no authorization.
        req.deployment_name = "renamed".into();
        req.resource_prefix = "another-prefix".into();
        validate_gcp_federation_handoff(&req, Some("dep_reserved")).unwrap();
        assert!(validate_gcp_federation_handoff(&req, None).is_err());
        assert!(validate_gcp_federation_handoff(&req, Some("dep_recreated")).is_err());
        req.resources[0].resource_type = alien_core::RemoteBindings::RESOURCE_TYPE;
        assert!(validate_gcp_federation_handoff(&req, Some("dep_reserved")).is_err());
        req.platform = Platform::Kubernetes;
        req.base_platform = Some(Platform::Gcp);
        assert!(validate_gcp_federation_handoff(&req, Some("dep_reserved")).is_err());
        req.base_platform = Some(Platform::Aws);
        validate_gcp_federation_handoff(&req, None).unwrap();
    }

    /// Registration must expect exactly what the generators render, and a Live sandbox is the
    /// one resource where those two answers come from different predicates: setup installs its
    /// build role, so it registers, while the image belongs to a runtime controller. Reading the
    /// ownership answer here refuses a payload the emitter it shares a release with just
    /// produced — and refuses it after the customer's install has already reached CREATE_COMPLETE.
    #[test]
    fn a_live_sandbox_registers_even_though_setup_does_not_own_it() {
        let sandbox = alien_core::Sandbox::new("agents".to_string())
            .code(alien_core::SandboxCode::Image {
                image: "s3://acme-artifacts/agents/bundle.zip".to_string(),
                bundled_from: None,
            })
            .egress(alien_core::SandboxEgress::None)
            .lifecycle(alien_core::SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        let worker = Worker::new("api".to_string())
            .permissions("execution".to_string())
            .code(WorkerCode::Image {
                image: "example.com/api:latest".to_string(),
            })
            .build();
        let declared = Stack::new("declared".to_string())
            .add(sandbox, ResourceLifecycle::Live)
            .add(worker, ResourceLifecycle::Live)
            .build();

        let mut delivered = request();
        delivered.resources = vec![ImportedResource {
            id: "agents".to_string(),
            resource_type: alien_core::Sandbox::RESOURCE_TYPE,
            import_data: serde_json::json!({}),
        }];
        validate_import_handoff(&delivered, &declared)
            .expect("the payload the emitter renders must be accepted");

        let omitted = request();
        let error = validate_import_handoff(&omitted, &declared)
            .expect_err("a payload missing the sandbox's scaffolding must be refused");
        assert!(
            error.message.contains("agents"),
            "the refusal must name the missing resource"
        );

        // The Worker is the control: nothing in setup renders it, so delivering one is still the
        // second refusal. Widening the expected set to every Live resource would lose that.
        let mut over_delivered = delivered.clone();
        over_delivered.resources.push(ImportedResource {
            id: "api".to_string(),
            resource_type: Worker::RESOURCE_TYPE,
            import_data: serde_json::json!({}),
        });
        let error = validate_import_handoff(&over_delivered, &declared)
            .expect_err("a resource setup never renders must not be importable");
        assert!(
            error.message.contains("api") && !error.message.contains("agents"),
            "only the worker is unowned"
        );
    }

    fn kubernetes_pull_request(
        ownership: alien_core::KubernetesClusterOwnership,
        delivers_management: bool,
    ) -> StackImportRequest {
        let mut req = request();
        req.platform = Platform::Kubernetes;
        req.base_platform = Some(Platform::Aws);
        req.stack_settings = StackSettings {
            deployment_model: alien_core::DeploymentModel::Pull,
            setup_management: alien_core::SetupManagement::Manual,
            kubernetes: Some(alien_core::KubernetesSettings {
                cluster: Some(alien_core::KubernetesClusterSettings {
                    ownership,
                    namespace: None,
                    cloud: None,
                }),
                exposure: None,
            }),
            ..Default::default()
        };
        if delivers_management {
            req.resources = vec![ImportedResource {
                id: "management".to_string(),
                resource_type: alien_core::RemoteStackManagement::RESOURCE_TYPE,
                import_data: serde_json::json!({}),
            }];
        }
        req
    }

    /// Registers what the setup owns for a Kubernetes pull install on AWS, as the setup
    /// artifact does: every resource setup emits, plus the management identity when it
    /// delivers one.
    async fn register_kubernetes_pull(
        ownership: alien_core::KubernetesClusterOwnership,
        delivers_management: bool,
    ) -> crate::error::Result<()> {
        let mut req = kubernetes_pull_request(ownership, delivers_management);
        let source = Stack::new("app".into())
            .permission("execution", alien_core::PermissionProfile::new())
            .add(
                Worker::new("api".to_string())
                    .permissions("execution".to_string())
                    .code(WorkerCode::Image {
                        image: "example.com/api:latest".to_string(),
                    })
                    .build(),
                ResourceLifecycle::Live,
            )
            .build();
        let prepared = prepare_import_stack(source.clone(), &req, &req.stack_settings)
            .await
            .unwrap();
        let mut delivered: Vec<ImportedResource> = prepared
            .resources
            .iter()
            .filter(|(_, entry)| {
                alien_core::emits_package_scaffolding(
                    entry,
                    req.stack_settings.setup_management,
                    alien_core::SetupTarget::new(req.platform, req.base_platform),
                )
            })
            .map(|(id, entry)| ImportedResource {
                id: id.clone(),
                resource_type: entry.config.resource_type(),
                import_data: serde_json::json!({}),
            })
            .collect();
        if delivers_management && !delivered.iter().any(|resource| resource.id == "management") {
            delivered.push(ImportedResource {
                id: "management".to_string(),
                resource_type: alien_core::RemoteStackManagement::RESOURCE_TYPE,
                import_data: serde_json::json!({}),
            });
        }
        req.resources = delivered;
        let prepared = prepare_import_stack(source, &req, &req.stack_settings)
            .await
            .unwrap();
        validate_import_handoff(&req, &prepared)
    }

    /// The registration the Terraform module for an EKS cluster delivers, in both cluster modes:
    /// the cluster and the management identity the module creates for the Operator. The manager
    /// must expect the same set whether setup created the cluster or the customer already had it.
    #[tokio::test]
    async fn a_terraform_registration_for_an_existing_eks_cluster_is_accepted() {
        for ownership in [
            alien_core::KubernetesClusterOwnership::Managed,
            alien_core::KubernetesClusterOwnership::Existing,
        ] {
            register_kubernetes_pull(ownership, true)
                .await
                .unwrap_or_else(|error| panic!("{ownership:?}: {}", error.message));
        }
    }

    /// An external cluster brings its own workload identity: a delivered management identity is
    /// not setup-owned there, and a registration without one is complete.
    #[tokio::test]
    async fn an_external_cluster_registers_without_an_identity() {
        let ownership = alien_core::KubernetesClusterOwnership::External;
        register_kubernetes_pull(ownership, false).await.unwrap();
        let error = register_kubernetes_pull(ownership, true)
            .await
            .expect_err("an external cluster does not own a management identity");
        assert!(error.message.contains("management"), "{}", error.message);
    }

    /// Without a delivered identity, an existing cluster registers as before.
    #[tokio::test]
    async fn an_existing_cluster_registration_without_an_identity_is_unchanged() {
        register_kubernetes_pull(alien_core::KubernetesClusterOwnership::Existing, false)
            .await
            .unwrap();
    }

    /// A delivered management identity changes how the stack is prepared only for a Kubernetes
    /// existing cluster. Everywhere else the preparation is what it was without it: here a GCP
    /// setup delivering the identity and the quota activation, and an AWS setup whose new install
    /// adds the machine-secrets vault.
    #[tokio::test]
    async fn a_delivered_management_identity_leaves_other_platforms_preparation_unchanged() {
        let source = Stack::new("app".into())
            .permission("execution", alien_core::PermissionProfile::new())
            .add(
                Worker::new("api".to_string())
                    .permissions("execution".to_string())
                    .code(WorkerCode::Image {
                        image: "example.com/api:latest".to_string(),
                    })
                    .build(),
                ResourceLifecycle::Live,
            )
            .build();
        for (platform, delivered, resource_type) in [
            (
                Platform::Gcp,
                "enable-cloud-quotas",
                alien_core::ServiceActivation::RESOURCE_TYPE,
            ),
            (Platform::Aws, "secrets", alien_core::Vault::RESOURCE_TYPE),
        ] {
            let mut req = request();
            req.platform = platform;
            req.resources = vec![ImportedResource {
                id: delivered.to_string(),
                resource_type,
                import_data: serde_json::json!({}),
            }];
            let without = prepare_import_stack(source.clone(), &req, &req.stack_settings)
                .await
                .unwrap();
            req.resources.push(ImportedResource {
                id: "management".to_string(),
                resource_type: alien_core::RemoteStackManagement::RESOURCE_TYPE,
                import_data: serde_json::json!({}),
            });
            let with = prepare_import_stack(source.clone(), &req, &req.stack_settings)
                .await
                .unwrap();
            assert_eq!(
                without.resources.keys().collect::<Vec<_>>(),
                with.resources.keys().collect::<Vec<_>>(),
                "{platform:?}"
            );
        }
    }

    /// An empty state reads as a new install: an AWS sandbox released as an image gets its
    /// bundle bucket then. A delivered management identity must not hide that.
    #[tokio::test]
    async fn a_delivered_management_identity_keeps_the_aws_new_install_bundle_bucket() {
        let source = Stack::new("app".into())
            .add(
                alien_core::Sandbox::new("agents".to_string())
                    .code(alien_core::SandboxCode::Image {
                        image: "example.com/agents:latest".to_string(),
                        bundled_from: None,
                    })
                    .egress(alien_core::SandboxEgress::Allow)
                    .lifecycle(alien_core::SandboxLifecyclePolicy {
                        max_lifetime_seconds: None,
                        idle_pause_seconds: None,
                        ..Default::default()
                    })
                    .build(),
                ResourceLifecycle::Live,
            )
            .build();
        let mut req = request();
        req.management_config = Some(alien_core::ManagementConfig::Aws(
            alien_core::AwsManagementConfig {
                managing_role_arn: "arn:aws:iam::210987654321:role/manager".to_string(),
            },
        ));
        let without = prepare_import_stack(source.clone(), &req, &req.stack_settings)
            .await
            .unwrap();
        req.resources = vec![ImportedResource {
            id: "management".to_string(),
            resource_type: alien_core::RemoteStackManagement::RESOURCE_TYPE,
            import_data: serde_json::json!({}),
        }];
        let with = prepare_import_stack(source, &req, &req.stack_settings)
            .await
            .unwrap();
        assert_eq!(
            without.resources.keys().collect::<Vec<_>>(),
            with.resources.keys().collect::<Vec<_>>()
        );
    }

    /// An AWS stack whose daemon runs with host access, so without a permission profile.
    fn host_daemon_stack() -> Stack {
        let daemon = alien_core::Daemon::new("agent".to_string())
            .cluster("compute".to_string())
            .code(alien_core::DaemonCode::Image {
                image: "example.com/agent:latest".to_string(),
            })
            .cpu(alien_core::ResourceSpec {
                min: "0.25".to_string(),
                desired: "0.25".to_string(),
            })
            .memory(alien_core::ResourceSpec {
                min: "128Mi".to_string(),
                desired: "128Mi".to_string(),
            })
            .runtime(alien_core::DaemonRuntime {
                network_mode: Some("host".to_string()),
                ..Default::default()
            })
            .build();
        Stack::new("agents".into())
            .add(
                alien_core::ComputeCluster::new("compute".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .add(daemon, ResourceLifecycle::Live)
            .build()
    }

    /// The resources a setup registers for `prepared`, as the generators decide them.
    fn registered(req: &StackImportRequest, prepared: &Stack) -> Vec<ImportedResource> {
        prepared
            .resources()
            .filter(|(_, entry)| {
                alien_core::emits_package_scaffolding(
                    entry,
                    req.stack_settings.setup_management,
                    alien_core::SetupTarget::new(req.platform, req.base_platform),
                )
            })
            .map(|(id, entry)| ImportedResource {
                id: id.clone(),
                resource_type: entry.config.resource_type(),
                import_data: serde_json::json!({}),
            })
            .collect()
    }

    /// Why a host daemon's secret reader role is part of the secrets vault and not a setup
    /// resource of its own: a manager checks that a registration holds exactly the setup
    /// resources it expects. A new resource, here the role of a `daemon-secrets` profile, is
    /// refused by a manager that does not expect it, and its absence is refused by one that does.
    #[tokio::test]
    async fn a_new_setup_resource_is_refused_by_a_manager_of_the_other_version() {
        let req = request();
        let before = host_daemon_stack();
        let mut after = before.clone();
        // The reader as a setup resource of its own: a permission profile's role.
        after.permissions.profiles.insert(
            "host-reader".to_string(),
            alien_core::PermissionProfile::new(),
        );
        let old_manager = prepare_import_stack(before, &req, &req.stack_settings)
            .await
            .unwrap();
        let new_manager = prepare_import_stack(after, &req, &req.stack_settings)
            .await
            .unwrap();
        let old_package = StackImportRequest {
            resources: registered(&req, &old_manager),
            ..request()
        };
        let new_package = StackImportRequest {
            resources: registered(&req, &new_manager),
            ..request()
        };
        validate_import_handoff(&old_package, &old_manager).unwrap();
        validate_import_handoff(&new_package, &new_manager).unwrap();

        let error = validate_import_handoff(&new_package, &old_manager).unwrap_err();
        assert!(
            error.message.contains("setup does not own")
                && error.message.contains("host-reader-sa"),
            "{}",
            error.message
        );
        let error = validate_import_handoff(&old_package, &new_manager).unwrap_err();
        assert!(
            error
                .message
                .contains("missing setup-owned resources: host-reader-sa"),
            "{}",
            error.message
        );
    }

    /// The secrets vault carries the host daemons' secret reader. A daemon-only stack gets the
    /// vault for it, so a package from before has no vault: it still registers, without one, and
    /// a package with the reader registers with it.
    #[tokio::test]
    async fn packages_from_before_and_after_the_reader_register_a_host_daemon_stack() {
        let source = host_daemon_stack();
        let mut new_package = StackImportRequest {
            setup_import_format_version:
                alien_core::import::DAEMON_SECRETS_READER_SETUP_IMPORT_FORMAT_VERSION,
            resources: vec![ImportedResource {
                id: alien_core::SECRETS_VAULT_ID.to_string(),
                resource_type: alien_core::Vault::RESOURCE_TYPE,
                import_data: serde_json::json!({}),
            }],
            ..request()
        };
        let with_reader =
            prepare_import_stack(source.clone(), &new_package, &new_package.stack_settings)
                .await
                .unwrap();
        assert!(with_reader
            .resources
            .contains_key(alien_core::SECRETS_VAULT_ID));
        new_package.resources = registered(&new_package, &with_reader);
        validate_import_handoff(&new_package, &with_reader).unwrap();

        let mut old_package = request();
        old_package.resources = registered(&old_package, &with_reader)
            .into_iter()
            .filter(|resource| resource.id != alien_core::SECRETS_VAULT_ID)
            .collect();
        let without_reader =
            prepare_import_stack(source, &old_package, &old_package.stack_settings)
                .await
                .unwrap();
        assert!(!without_reader
            .resources
            .contains_key(alien_core::SECRETS_VAULT_ID));
        validate_import_handoff(&old_package, &without_reader).unwrap();
    }

    /// An older package is let off the vault only when the reader is its sole reason. When the
    /// stack needs the vault for anything else, a package without it is still refused.
    #[tokio::test]
    async fn an_older_package_still_needs_a_vault_the_stack_needs_otherwise() {
        let with_worker = {
            let mut stack = host_daemon_stack();
            stack.resources.insert(
                "api".to_string(),
                alien_core::ResourceEntry {
                    config: alien_core::Resource::new(
                        Worker::new("api".to_string())
                            .code(WorkerCode::Image {
                                image: "example.com/api:latest".to_string(),
                            })
                            .permissions("api".to_string())
                            .build(),
                    ),
                    lifecycle: ResourceLifecycle::Live,
                    dependencies: Vec::new(),
                    display_name: None,
                    description: None,
                    remote_access: false,
                    enabled_when: None,
                },
            );
            stack
                .permissions
                .profiles
                .insert("api".to_string(), alien_core::PermissionProfile::new());
            stack
        };
        let with_profiled_daemon = {
            let mut stack = host_daemon_stack();
            stack.resources.insert(
                "web".to_string(),
                alien_core::ResourceEntry {
                    config: alien_core::Resource::new(
                        alien_core::Daemon::new("web".to_string())
                            .cluster("compute".to_string())
                            .code(alien_core::DaemonCode::Image {
                                image: "example.com/web:latest".to_string(),
                            })
                            .cpu(alien_core::ResourceSpec {
                                min: "0.25".to_string(),
                                desired: "0.25".to_string(),
                            })
                            .memory(alien_core::ResourceSpec {
                                min: "128Mi".to_string(),
                                desired: "128Mi".to_string(),
                            })
                            .permissions("web".to_string())
                            .build(),
                    ),
                    lifecycle: ResourceLifecycle::Live,
                    dependencies: Vec::new(),
                    display_name: None,
                    description: None,
                    remote_access: false,
                    enabled_when: None,
                },
            );
            stack
                .permissions
                .profiles
                .insert("web".to_string(), alien_core::PermissionProfile::new());
            stack
        };
        for (case, stack) in [
            ("worker", with_worker),
            ("profiled daemon", with_profiled_daemon),
        ] {
            let mut old_package = request();
            let as_registered =
                prepare_import_stack(stack.clone(), &old_package, &old_package.stack_settings)
                    .await
                    .unwrap();
            assert!(
                as_registered
                    .resources
                    .contains_key(alien_core::SECRETS_VAULT_ID),
                "{case}"
            );
            // Everything an older package registers for this stack, except the vault.
            old_package.resources = registered(&old_package, &as_registered)
                .into_iter()
                .filter(|resource| resource.id != alien_core::SECRETS_VAULT_ID)
                .collect();
            let prepared = prepare_import_stack(stack, &old_package, &old_package.stack_settings)
                .await
                .unwrap();
            let error = validate_import_handoff(&old_package, &prepared).unwrap_err();
            assert!(
                error
                    .message
                    .contains("missing setup-owned resources: secrets."),
                "{case}: {}",
                error.message
            );
        }
    }

    #[tokio::test]
    async fn old_gcp_handoff_only_omits_implicit_quota_activation() {
        let mut req = request();
        req.platform = Platform::Gcp;
        let source = Stack::new("legacy".into()).build();
        let prepared = prepare_import_stack(source, &req, &req.stack_settings)
            .await
            .unwrap();
        assert!(!prepared.resources.contains_key("enable-cloud-quotas"));
        validate_import_handoff(&req, &prepared).unwrap();

        // An explicitly requested activation remains required, including this
        // API. Backwards compatibility must not weaken ordinary setup ownership.
        for service in ["cloudquotas.googleapis.com", "compute.googleapis.com"] {
            let source = Stack::new("explicit".into())
                .add(
                    alien_core::ServiceActivation::new("enable-cloud-quotas".into())
                        .service_name(service.into())
                        .build(),
                    ResourceLifecycle::Frozen,
                )
                .build();
            // Internal setup resources are not legal source-template resources;
            // exercise the ownership guard directly with the prepared shape.
            let error = validate_import_handoff(&req, &source).unwrap_err();
            assert!(error.message.contains("enable-cloud-quotas"));
        }
    }

    fn record(prepared_stack: Stack) -> DeploymentRecord {
        DeploymentRecord {
            supplied_stacks: None,
            id: "deployment".to_string(),
            workspace_id: "workspace".to_string(),
            project_id: "project".to_string(),
            name: "deployment".to_string(),
            deployment_group_id: "group".to_string(),
            platform: Platform::Aws,
            deployment_protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            base_platform: None,
            status: "running".to_string(),
            stack_settings: Some(Default::default()),
            stack_state: Some(StackState::new(Platform::Aws)),
            environment_info: None,
            runtime_metadata: Some(RuntimeMetadata {
                prepared_stack: Some(prepared_stack),
                last_synced_env_vars_hash: Some("env-hash".to_string()),
                registry_access_granted: true,
                ..RuntimeMetadata::default()
            }),
            current_release_id: Some("release".to_string()),
            desired_release_id: Some("release".to_string()),
            configuration_revision: None,
            import_source: None,
            setup_method: None,
            setup_metadata: None,
            setup_target: Some("target".to_string()),
            setup_fingerprint: Some("fingerprint".to_string()),
            setup_drift_digest: None,
            setup_fingerprint_version: Some(1),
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

    #[test]
    fn kept_compute_takes_setups_choice_only_for_what_the_release_adds() {
        use alien_core::{CapacityGroup, ComputeCluster, ComputePoolSelection, ComputeSettings};
        let fixed = |machines| ComputePoolSelection::Fixed {
            machines,
            machine: None,
            failure_domains: None,
            data_disk_gib: None,
        };
        let compute = |pools: &[(&str, u32)]| ComputeSettings {
            pools: pools
                .iter()
                .map(|(pool, machines)| (pool.to_string(), fixed(*machines)))
                .collect(),
            containers: Default::default(),
        };
        let mut cluster = ComputeCluster::new("compute".to_string()).build();
        cluster.capacity_groups = ["general", "unsaved"]
            .map(|pool| CapacityGroup {
                group_id: pool.to_string(),
                instance_type: None,
                profile: None,
                min_size: 1,
                max_size: 1,
                scale_policy: None,
                nested_virtualization: None,
                data_disk_gib_range: None,
            })
            .to_vec();
        let mut existing = record(Stack::new("stack".to_string()).build());
        existing.import_source = Some(alien_core::import::ImportSourceKind::Terraform);
        existing.stack_settings.as_mut().unwrap().compute = Some(compute(&[("general", 2)]));
        existing.stack_state.as_mut().unwrap().resources.insert(
            "compute".to_string(),
            StackResourceState::new_pending(
                "compute-cluster".to_string(),
                alien_core::Resource::new(cluster),
                Some(ResourceLifecycle::Frozen),
                vec![],
            ),
        );
        let mut req = request();
        req.stack_settings.compute = Some(compute(&[("general", 1), ("unsaved", 3), ("new", 1)]));

        assert_eq!(
            compute_kept_over_setup(&existing, Some("next"), &req.stack_settings),
            Some(compute(&[("general", 2), ("new", 1)]))
        );
        assert_eq!(
            compute_kept_over_setup(&existing, Some("release"), &req.stack_settings),
            Some(compute(&[("general", 2)])),
            "the installed release adds nothing"
        );
        let signing = serde_json::from_value(serde_json::json!({
            "fingerprint": format!("SHA256:{}", "ab".repeat(32)),
            "channel": "production",
        }))
        .unwrap();
        existing.stack_settings.as_mut().unwrap().signing = Some(signing);
        assert_eq!(
            compute_kept_over_setup(&existing, Some("next"), &req.stack_settings),
            Some(compute(&[("general", 2)])),
            "a signed install takes no compute from setup"
        );
        existing.stack_settings.as_mut().unwrap().compute = None;
        assert_eq!(
            compute_kept_over_setup(&existing, Some("next"), &req.stack_settings),
            None
        );
    }

    /// Release D drops pool `jobs`, which the installed release C named: the compute kept over
    /// setup must lose it, or it is saved with a pool the release no longer has (ALIEN-9805).
    #[test]
    fn kept_compute_loses_a_pool_the_release_removes() {
        use crate::traits::drop_removed_pools;
        use alien_core::{CapacityGroup, ComputeCluster, ComputePoolSelection, ComputeSettings};
        let fixed = |machines| ComputePoolSelection::Fixed {
            machines,
            machine: None,
            failure_domains: None,
            data_disk_gib: None,
        };
        let mut cluster = ComputeCluster::new("compute".to_string()).build();
        cluster.capacity_groups = vec![CapacityGroup {
            group_id: "general".to_string(),
            instance_type: None,
            profile: None,
            min_size: 1,
            max_size: 3,
            scale_policy: None,
            nested_virtualization: None,
            data_disk_gib_range: None,
        }];
        let collector = alien_core::Container::new("collector".to_string())
            .code(alien_core::ContainerCode::Image {
                image: "collector:latest".to_string(),
            })
            .cpu(alien_core::ResourceSpec {
                min: "1".to_string(),
                desired: "1".to_string(),
            })
            .memory(alien_core::ResourceSpec {
                min: "1Gi".to_string(),
                desired: "1Gi".to_string(),
            })
            .permissions("web".to_string())
            .pool("telemetry".to_string())
            .build();
        let mut batch = collector.clone();
        batch.id = "batch".to_string();
        batch.pool = Some("jobs".to_string());
        let release_c = Stack::new("stack".to_string())
            .add(cluster.clone(), ResourceLifecycle::Frozen)
            .add(collector.clone(), ResourceLifecycle::Live)
            .add(batch, ResourceLifecycle::Live)
            .build();
        let release_d = Stack::new("stack".to_string())
            .add(cluster, ResourceLifecycle::Frozen)
            .add(collector, ResourceLifecycle::Live)
            .build();
        let mut kept = ComputeSettings {
            pools: [("general", 2), ("telemetry", 2), ("jobs", 2), ("generated", 1)]
                .into_iter()
                .map(|(pool, machines)| (pool.to_string(), fixed(machines)))
                .collect(),
            containers: Default::default(),
        };

        let mut same = kept.clone();
        drop_removed_pools(&mut same, [&release_c], [&release_c]);
        assert_eq!(same, kept, "the installed release removes nothing");

        drop_removed_pools(&mut kept, [&release_c], [&release_d]);

        let mut pools: Vec<&str> = kept.pools.keys().map(String::as_str).collect();
        pools.sort_unstable();
        assert_eq!(
            pools,
            ["general", "generated", "telemetry"],
            "the pool only the installed release names goes; one no release names stays"
        );
    }

    fn stack(live_id: &str, frozen_id: &str) -> Stack {
        Stack::new("stack".to_string())
            .add(
                Storage::new(frozen_id.to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .add(
                Worker::new(live_id.to_string())
                    .code(WorkerCode::Image {
                        image: "image".to_string(),
                    })
                    .permissions("default".to_string())
                    .build(),
                ResourceLifecycle::Live,
            )
            .build()
    }

    /// CloudFormation rolls a failed setup update back by registering the setup it had before.
    /// The import of the update left the installed stack as the baseline with its authorization
    /// pending, and the rollback delivers only the baseline's resources.
    #[test]
    fn a_registration_of_the_installed_setup_is_a_rollback_while_an_update_is_pending() {
        let baseline = stack("worker", "data");
        let mut existing = record(baseline);
        existing
            .runtime_metadata
            .as_mut()
            .unwrap()
            .setup_update_authorization = Some(SetupUpdateAuthorization {
            nonce: "nonce".into(),
            baseline_frozen_digest: "baseline".into(),
            target_frozen_digest: "target".into(),
            release_id: "release".into(),
            setup_target: "target".into(),
            setup_fingerprint: "new-artifact".into(),
            setup_fingerprint_version: 1,
        });
        existing.setup_metadata = Some(serde_json::json!({
            INSTALLED_SETUP_FINGERPRINT: "old-artifact",
            INSTALLED_SETUP_FINGERPRINT_VERSION: 1,
        }));
        let mut rollback = request();
        rollback.setup_fingerprint = "old-artifact".into();
        rollback.resources = vec![ImportedResource {
            id: "data".into(),
            resource_type: Storage::RESOURCE_TYPE,
            import_data: serde_json::json!({}),
        }];
        assert!(is_rollback_to_installed_setup(&existing, &rollback));

        // The pending update's own artifact is imported, not acknowledged.
        let mut update = rollback.clone();
        update.setup_fingerprint = "new-artifact".into();
        assert!(!is_rollback_to_installed_setup(&existing, &update));

        // A corrected update keeps every resource id but is not the installed artifact.
        let mut corrected = rollback.clone();
        corrected.setup_fingerprint = "corrected-artifact".into();
        assert!(!is_rollback_to_installed_setup(&existing, &corrected));

        // An update registered before the installed artifact was recorded, whose row lane is the
        // update's own, has no rollback shortcut.
        let mut unrecorded = existing.clone();
        unrecorded.setup_metadata = None;
        unrecorded.setup_fingerprint = Some("new-artifact".into());
        assert!(!is_rollback_to_installed_setup(&unrecorded, &rollback));

        // Resources the installed setup does not own, or missing ones, still go through the import.
        let mut other = rollback.clone();
        other.resources.push(ImportedResource {
            id: "files".into(),
            resource_type: Storage::RESOURCE_TYPE,
            import_data: serde_json::json!({}),
        });
        assert!(!is_rollback_to_installed_setup(&existing, &other));
        let mut missing = rollback.clone();
        missing.resources.clear();
        assert!(!is_rollback_to_installed_setup(&existing, &missing));

        // Another setup lane is never the installed setup.
        let mut other_lane = rollback.clone();
        other_lane.setup_target = "other".into();
        assert!(!is_rollback_to_installed_setup(&existing, &other_lane));

        // With no update pending there is nothing to roll back from.
        existing
            .runtime_metadata
            .as_mut()
            .unwrap()
            .setup_update_authorization = None;
        assert!(!is_rollback_to_installed_setup(&existing, &rollback));
    }

    /// The platform's store records an update's lane only when it is applied: the record has no
    /// setup metadata and its row lane stays the installed artifact while the update is pending.
    #[test]
    fn a_rollback_is_recognised_when_the_row_keeps_the_installed_lane() {
        let mut existing = record(stack("worker", "data"));
        existing
            .runtime_metadata
            .as_mut()
            .unwrap()
            .setup_update_authorization = Some(SetupUpdateAuthorization {
            nonce: "nonce".into(),
            baseline_frozen_digest: "baseline".into(),
            target_frozen_digest: "target".into(),
            release_id: "release".into(),
            setup_target: "target".into(),
            setup_fingerprint: "new-artifact".into(),
            setup_fingerprint_version: 1,
        });
        existing.setup_metadata = None;
        existing.setup_fingerprint = Some("old-artifact".into());
        let mut rollback = request();
        rollback.setup_fingerprint = "old-artifact".into();
        rollback.resources = vec![ImportedResource {
            id: "data".into(),
            resource_type: Storage::RESOURCE_TYPE,
            import_data: serde_json::json!({}),
        }];
        assert!(is_rollback_to_installed_setup(&existing, &rollback));

        // The pending update's own artifact is imported.
        let mut update = rollback.clone();
        update.setup_fingerprint = "new-artifact".into();
        assert!(!is_rollback_to_installed_setup(&existing, &update));

        // A corrected update is neither the installed nor the pending artifact.
        let mut corrected = rollback.clone();
        corrected.setup_fingerprint = "corrected-artifact".into();
        assert!(!is_rollback_to_installed_setup(&existing, &corrected));

        // When the row's lane is the pending update's, there is no installed lane to return to.
        let mut replaced = existing.clone();
        replaced.setup_fingerprint = Some("new-artifact".into());
        assert!(!is_rollback_to_installed_setup(&replaced, &rollback));

        // With no update pending there is nothing to roll back from.
        existing
            .runtime_metadata
            .as_mut()
            .unwrap()
            .setup_update_authorization = None;
        assert!(!is_rollback_to_installed_setup(&existing, &rollback));
    }

    fn state_with_frozen(id: &str) -> StackState {
        let mut state = StackState::new(Platform::Aws);
        let mut resource = alien_core::StackResourceState::new_pending(
            "storage".into(),
            alien_core::Resource::new(Storage::new(id.to_string()).build()),
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        resource.status = ResourceStatus::Running;
        state.resources.insert(id.to_string(), resource);
        state
    }

    fn previous_setup_record() -> (DeploymentRecord, StackImportRequest) {
        let baseline = stack("worker", "data");
        let mut existing = record(baseline.clone());
        // A hosted control plane's record: no setup metadata, the row lane is replaced when the update is
        // applied.
        existing.setup_metadata = None;
        existing.setup_fingerprint = Some("new-artifact".into());
        existing.current_release_id = Some("update-release".into());
        existing.runtime_metadata.as_mut().unwrap().previous_setup =
            Some(alien_core::PreviousSetup {
                setup_target: "target".into(),
                setup_fingerprint: "old-artifact".into(),
                setup_fingerprint_version: 1,
                release_id: Some("old-release".into()),
                running_release_id: None,
                setup_release_id: None,
                update_release_id: "update-release".into(),
                update_setup_fingerprint: "new-artifact".into(),
                update_prepared_stack: None,
                prepared_stack: baseline,
                frozen_resources: Default::default(),
                persisted_gate_answers: Default::default(),
                recorded_at: chrono::Utc::now(),
                restored: false,
                restored_request_digest: None,
                frozen_state_unchanged: false,
            });
        let mut rollback = request();
        rollback.setup_fingerprint = "old-artifact".into();
        rollback.resources = vec![ImportedResource {
            id: "data".into(),
            resource_type: Storage::RESOURCE_TYPE,
            import_data: serde_json::json!({}),
        }];
        (existing, rollback)
    }

    /// A pending update whose setup was never imported leaves the installed resources in the stack
    /// state, so its rollback is the no-op; once the update's resources were imported it restores.
    #[test]
    fn a_pending_update_is_restored_only_after_its_setup_was_imported() {
        let (mut existing, _) = previous_setup_record();
        let previous = existing
            .runtime_metadata
            .as_ref()
            .unwrap()
            .previous_setup
            .clone()
            .unwrap();
        // Applied (no authorization): always the update's setup.
        assert!(update_setup_was_imported(&existing, &previous));

        let metadata = existing.runtime_metadata.as_mut().unwrap();
        metadata.setup_update_authorization = Some(SetupUpdateAuthorization {
            nonce: "n".into(),
            baseline_frozen_digest: "a".into(),
            target_frozen_digest: "b".into(),
            release_id: "update-release".into(),
            setup_target: "target".into(),
            setup_fingerprint: "new-artifact".into(),
            setup_fingerprint_version: 1,
        });
        // The stack state still holds exactly the previous setup's frozen resources.
        let mut previous = previous;
        previous.frozen_resources = Default::default();
        assert!(!update_setup_was_imported(&existing, &previous));
        // A frozen resource only the update holds.
        let extra = alien_core::StackResourceState::new_pending(
            "storage".into(),
            alien_core::Resource::new(Storage::new("update-only".to_string()).build()),
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        existing
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .insert("update-only".into(), extra);
        assert!(update_setup_was_imported(&existing, &previous));
    }

    /// An update that changes only permissions or a live resource's setup leaves the setup-owned
    /// configuration as it was, so the stack state cannot show it was imported: the record says so.
    #[test]
    fn an_update_that_left_setup_resources_unchanged_counts_as_imported() {
        let (mut existing, _) = previous_setup_record();
        let mut previous = existing
            .runtime_metadata
            .as_ref()
            .unwrap()
            .previous_setup
            .clone()
            .unwrap();
        previous.frozen_resources = Default::default();
        existing
            .runtime_metadata
            .as_mut()
            .unwrap()
            .setup_update_authorization = Some(SetupUpdateAuthorization {
            nonce: "n".into(),
            baseline_frozen_digest: "a".into(),
            target_frozen_digest: "b".into(),
            release_id: "update-release".into(),
            setup_target: "target".into(),
            setup_fingerprint: "new-artifact".into(),
            setup_fingerprint_version: 1,
        });
        assert!(!update_setup_was_imported(&existing, &previous));
        previous.frozen_state_unchanged = true;
        assert!(update_setup_was_imported(&existing, &previous));

        // Recorded when the update registers: the imported state equals the held one.
        let state = existing.stack_state.clone().unwrap();
        let recorded = previous_setup_before_update(
            &existing,
            &Stack::new("s".into()).build(),
            &Stack::new("u".into()).build(),
            &state,
            "update-release",
            &request(),
            Default::default(),
        )
        .unwrap();
        assert!(recorded.frozen_state_unchanged);
    }

    /// Update Bp's setup was registered and its release failed (Bp's authorization stays pending),
    /// then update B2's setup registers. CloudFormation rolls B2's update back to Bp's setup, so
    /// the record B2 leaves must describe Bp's setup, not the setup before Bp.
    #[test]
    fn a_second_update_registered_after_a_failed_one_records_the_setup_it_replaces() {
        let (mut existing, _) = previous_setup_record();
        let bp_stack = stack("worker", "bp-data");
        let metadata = existing.runtime_metadata.as_mut().unwrap();
        metadata
            .previous_setup
            .as_mut()
            .unwrap()
            .update_prepared_stack = Some(Box::new(bp_stack.clone()));
        metadata.setup_update_authorization = Some(SetupUpdateAuthorization {
            nonce: "n".into(),
            baseline_frozen_digest: "a".into(),
            target_frozen_digest: "b".into(),
            release_id: "update-release".into(),
            setup_target: "target".into(),
            setup_fingerprint: "new-artifact".into(),
            setup_fingerprint_version: 1,
        });
        // The release that ran before both updates is still current; Bp's release failed. Bp's
        // setup was applied: its frozen resource is in the stack state.
        existing.current_release_id = Some("old-release".into());
        existing.status = "update-failed".into();
        existing.stack_state = Some(state_with_frozen("bp-data"));

        let mut b2 = request();
        b2.setup_fingerprint = "b2-artifact".into();
        let mut b2_stack = stack("worker", "data");
        b2_stack.permissions.management = alien_core::permissions::ManagementPermissions::Extend(
            alien_core::permissions::PermissionProfile::new()
                .resource("data", ["storage/data-read"]),
        );
        let metadata = reimport_runtime_metadata(
            &existing,
            &b2_stack,
            &StackState::new(Platform::Aws),
            "b2-release",
            &b2,
            Default::default(),
        )
        .expect("the second update registers");

        let previous = metadata
            .previous_setup
            .expect("B2's update records a step back");
        assert_eq!(
            previous.setup_fingerprint, "new-artifact",
            "the setup before B2 is Bp's"
        );
        assert_eq!(previous.update_setup_fingerprint, "b2-artifact");
        assert_eq!(previous.update_release_id, "b2-release");
        assert_eq!(previous.restore_release_id(), Some("old-release"));
        // A manager that knows only `releaseId` (its old meaning: the release that ran) reads
        // the running release from the written record, never the failed update's release.
        let written = serde_json::to_value(&previous).unwrap();
        assert_eq!(written["releaseId"], "old-release");
        assert!(written.get("runningReleaseId").is_none());
        assert_eq!(written["setupReleaseId"], "update-release");
        assert_eq!(
            previous.prepared_stack, bp_stack,
            "Bp's prepared stack, not the baseline's"
        );

        // B2's release was applied (authorization consumed), then the stack rolled back: Bp's
        // setup registers again and returns to the release that ran with it.
        let mut applied = existing.clone();
        applied.runtime_metadata = Some(RuntimeMetadata {
            previous_setup: Some(previous),
            setup_update_authorization: None,
            ..applied.runtime_metadata.clone().unwrap()
        });
        applied.setup_fingerprint = Some("b2-artifact".into());
        applied.current_release_id = Some("b2-release".into());
        applied.desired_release_id = None;
        applied.status = "running".into();
        let mut rollback = request();
        rollback.setup_fingerprint = "new-artifact".into();
        rollback.resources = vec![ImportedResource {
            id: "bp-data".into(),
            resource_type: Storage::RESOURCE_TYPE,
            import_data: serde_json::json!({}),
        }];
        let restored = previous_setup_to_restore(&applied, &rollback)
            .expect("Bp's setup registering again is a restore");
        assert_eq!(restored.restore_release_id(), Some("old-release"));
    }

    /// Update Bp's setup registered and its release failed, and Bp's setup was adopted, so the row
    /// carries Bp's setup lane while it still runs the installed release. Then update B2's setup
    /// registered, recording Bp's setup as the one to return to, and CloudFormation rolled B2's
    /// update back before B2's release was applied. Bp's setup registering again must restore,
    /// with no allowance for a row lane that differs from the recorded one.
    #[test]
    fn a_rollback_to_a_failed_updates_setup_restores_when_the_row_carries_that_setup()
    {
        let (mut existing, _) = previous_setup_record();
        let bp_stack = stack("worker", "bp-data");
        let metadata = existing.runtime_metadata.as_mut().unwrap();
        metadata
            .previous_setup
            .as_mut()
            .unwrap()
            .update_prepared_stack = Some(Box::new(bp_stack.clone()));
        metadata.setup_update_authorization = Some(SetupUpdateAuthorization {
            nonce: "n".into(),
            baseline_frozen_digest: "a".into(),
            target_frozen_digest: "b".into(),
            release_id: "update-release".into(),
            setup_target: "target".into(),
            setup_fingerprint: "new-artifact".into(),
            setup_fingerprint_version: 1,
        });
        // The installed release and setup lane are still the row's: Bp's release failed.
        existing.current_release_id = Some("old-release".into());
        existing.setup_fingerprint = Some("new-artifact".into());
        existing.setup_target = Some("target".into());
        existing.setup_fingerprint_version = Some(1);
        existing.status = "update-failed".into();
        existing.stack_state = Some(state_with_frozen("bp-data"));

        let mut b2 = request();
        b2.setup_fingerprint = "b2-artifact".into();
        let mut b2_stack = stack("worker", "data");
        b2_stack.permissions.management = alien_core::permissions::ManagementPermissions::Extend(
            alien_core::permissions::PermissionProfile::new()
                .resource("data", ["storage/data-read"]),
        );
        let metadata = reimport_runtime_metadata(
            &existing,
            &b2_stack,
            &StackState::new(Platform::Aws),
            "b2-release",
            &b2,
            Default::default(),
        )
        .expect("the second update registers");
        let mut after_b2 = existing.clone();
        after_b2.runtime_metadata = Some(metadata);

        let mut rollback = request();
        rollback.setup_fingerprint = "new-artifact".into();
        rollback.resources = vec![ImportedResource {
            id: "bp-data".into(),
            resource_type: Storage::RESOURCE_TYPE,
            import_data: serde_json::json!({}),
        }];
        let result = previous_setup_restore_check(&after_b2, &rollback);
        let previous = result.expect("the rollback restores");
        // The deployment returns to the release it ran, not to the failed update's release that
        // the recorded setup belongs to.
        assert_eq!(previous.restore_release_id(), Some("old-release"));
        assert_eq!(previous.release_id.as_deref(), Some("old-release"));
        assert_eq!(previous.setup_release_id.as_deref(), Some("update-release"));
        assert_eq!(previous.setup_fingerprint, "new-artifact");
    }

    /// A rollback of an update whose release never reached the row (the first update's rollout
    /// failed, its setup was adopted) leaves the row on the installed release and installed setup.
    /// The restore passes the row-lane clause on its own, without the chained-step allowance.
    #[test]
    fn a_rollback_with_the_row_on_the_installed_setup_restores_without_the_chained_allowance() {
        let (mut existing, rollback) = previous_setup_record();
        existing.current_release_id = Some("old-release".into());
        existing.setup_fingerprint = Some("old-artifact".into());
        existing.setup_target = Some("target".into());
        existing.setup_fingerprint_version = Some(1);
        let previous = existing
            .runtime_metadata
            .as_ref()
            .unwrap()
            .previous_setup
            .as_ref()
            .unwrap();
        // The row's lane is the recorded previous setup itself, so the lane clause holds directly.
        assert_eq!(
            existing.setup_fingerprint.as_deref(),
            Some(previous.setup_fingerprint.as_str())
        );
        assert_eq!(
            previous_setup_restore_check(&existing, &rollback).map(|p| p.restore_release_id()),
            Ok(Some("old-release"))
        );
    }

    /// An unrelated setup change replaces the record. A later registration of the older setup is
    /// then not a restore, even though the row still runs the installed release.
    #[test]
    fn a_rollback_after_an_unrelated_setup_change_does_not_restore() {
        let (mut existing, rollback) = previous_setup_record();
        existing.current_release_id = Some("old-release".into());
        existing.setup_fingerprint = Some("old-artifact".into());
        existing.setup_target = Some("target".into());
        existing.setup_fingerprint_version = Some(1);
        existing.status = "update-failed".into();
        let installed_stack = stack("worker", "data");
        let mut unrelated = request();
        unrelated.setup_fingerprint = "unrelated-artifact".into();
        let metadata = reimport_runtime_metadata(
            &existing,
            &installed_stack,
            &StackState::new(Platform::Aws),
            "unrelated-release",
            &unrelated,
            Default::default(),
        )
        .expect("the unrelated setup registers");
        let mut after = existing.clone();
        after.runtime_metadata = Some(metadata);
        // The record now describes the unrelated step: the older setup is not what it returns to.
        let result = previous_setup_restore_check(&after, &rollback);
        assert!(
            result.is_err(),
            "restored to {:?}",
            result.map(|p| p.restore_release_id())
        );
    }

    /// The installed-setup rollback is accepted on main without a recorded previous setup. The
    /// refusal of a replaced setup must not catch it, even when the record cannot restore (no
    /// release recorded, or a fingerprint version the row does not run).
    #[test]
    fn the_replaced_setup_guard_leaves_the_installed_setup_rollback_alone() {
        let (mut existing, rollback) = previous_setup_record();
        let metadata = existing.runtime_metadata.as_mut().unwrap();
        metadata.setup_update_authorization = Some(SetupUpdateAuthorization {
            nonce: "n".into(),
            baseline_frozen_digest: "a".into(),
            target_frozen_digest: "b".into(),
            release_id: "update-release".into(),
            setup_target: "target".into(),
            setup_fingerprint: "new-artifact".into(),
            setup_fingerprint_version: 1,
        });
        // The installed lane is the setup before the update; the row already runs the update's.
        existing.setup_metadata = Some(serde_json::json!({
            INSTALLED_SETUP_FINGERPRINT: "old-artifact",
            INSTALLED_SETUP_FINGERPRINT_VERSION: 1,
        }));
        existing.setup_target = Some("target".into());
        existing.setup_fingerprint_version = Some(1);
        assert!(is_rollback_to_installed_setup(&existing, &rollback));

        // A record that names no release cannot restore.
        let previous = existing
            .runtime_metadata
            .as_mut()
            .unwrap()
            .previous_setup
            .as_mut()
            .unwrap();
        previous.release_id = None;
        previous.running_release_id = None;
        assert!(previous_setup_to_restore(&existing, &rollback).is_none());
        assert!(registers_replaced_setup(&existing, &rollback));
        assert!(!refuses_replaced_setup(&existing, &rollback));
    }

    /// Bp's own artifact registering again while its update is pending (a resend) keeps the record
    /// of the setup before Bp, so a later rollback to that setup still restores.
    #[test]
    fn the_pending_updates_artifact_registered_again_keeps_the_older_step() {
        let (mut existing, _) = previous_setup_record();
        let bp_stack = stack("worker", "bp-data");
        let metadata = existing.runtime_metadata.as_mut().unwrap();
        metadata
            .previous_setup
            .as_mut()
            .unwrap()
            .update_prepared_stack = Some(Box::new(bp_stack.clone()));
        metadata.setup_update_authorization = Some(SetupUpdateAuthorization {
            nonce: "n".into(),
            baseline_frozen_digest: "a".into(),
            target_frozen_digest: "b".into(),
            release_id: "update-release".into(),
            setup_target: "target".into(),
            setup_fingerprint: "new-artifact".into(),
            setup_fingerprint_version: 1,
        });
        existing.current_release_id = Some("old-release".into());
        existing.status = "update-failed".into();
        let mut again = request();
        again.setup_fingerprint = "new-artifact".into();
        let metadata = reimport_runtime_metadata(
            &existing,
            &bp_stack,
            &StackState::new(Platform::Aws),
            "update-release",
            &again,
            Default::default(),
        )
        .expect("Bp registers again");
        let previous = metadata.previous_setup.expect("the record is kept");
        assert_eq!(previous.setup_fingerprint, "old-artifact");
        assert_eq!(previous.update_setup_fingerprint, "new-artifact");
    }

    /// Bp's stack update already rolled back to the installed setup (nothing imported), so B2's
    /// registration must not record Bp as the setup before it.
    #[test]
    fn a_second_update_after_a_rolled_back_first_keeps_the_older_step() {
        let (mut existing, _) = previous_setup_record();
        let bp_stack = stack("worker", "bp-data");
        let metadata = existing.runtime_metadata.as_mut().unwrap();
        let previous = metadata.previous_setup.as_mut().unwrap();
        previous.update_prepared_stack = Some(Box::new(bp_stack));
        previous.frozen_state_unchanged = false;
        metadata.setup_update_authorization = Some(SetupUpdateAuthorization {
            nonce: "n".into(),
            baseline_frozen_digest: "a".into(),
            target_frozen_digest: "b".into(),
            release_id: "update-release".into(),
            setup_target: "target".into(),
            setup_fingerprint: "new-artifact".into(),
            setup_fingerprint_version: 1,
        });
        // The stack state still holds the installed setup's resources: Bp was never imported.
        existing.current_release_id = Some("old-release".into());
        existing.status = "update-failed".into();
        let mut b2 = request();
        b2.setup_fingerprint = "b2-artifact".into();
        let mut b2_stack = stack("worker", "data");
        b2_stack.permissions.management = alien_core::permissions::ManagementPermissions::Extend(
            alien_core::permissions::PermissionProfile::new()
                .resource("data", ["storage/data-read"]),
        );
        let metadata = reimport_runtime_metadata(
            &existing,
            &b2_stack,
            &StackState::new(Platform::Aws),
            "b2-release",
            &b2,
            Default::default(),
        )
        .expect("the second update registers");
        let previous = metadata.previous_setup.expect("a step back is recorded");
        assert_eq!(previous.setup_fingerprint, "old-artifact");
    }

    /// A registration that names the setup a deployment replaced, while the release has moved on
    /// and the rollback is no valid restore, is refused instead of taken at the newer release.
    #[test]
    fn a_registration_of_the_replaced_setup_that_is_no_restore_is_refused() {
        let (mut existing, mut rollback) = previous_setup_record();
        let previous = existing
            .runtime_metadata
            .as_ref()
            .unwrap()
            .previous_setup
            .clone()
            .unwrap();
        existing.setup_fingerprint = Some("b2-artifact".into());
        existing.current_release_id = Some("moved-release".into());
        existing.desired_release_id = None;
        existing.status = "running".into();
        assert!(previous_setup_to_restore(&existing, &rollback).is_none());
        assert!(registers_replaced_setup(&existing, &rollback));

        // The release it ran: a valid restore, not refused.
        existing.current_release_id = Some(previous.update_release_id.clone());
        existing.setup_fingerprint = Some(previous.update_setup_fingerprint.clone());
        assert!(!registers_replaced_setup(&existing, &rollback));

        // The row's own setup registering again (a repair rerun) is not affected.
        existing.setup_fingerprint = Some("b2-artifact".into());
        existing.current_release_id = Some("moved-release".into());
        rollback.setup_fingerprint = "b2-artifact".into();
        assert!(!registers_replaced_setup(&existing, &rollback));
    }

    /// A record written before the update's stack was recorded still deserializes, and a second
    /// update keeps its older step back instead of failing.
    #[test]
    fn a_record_written_before_the_update_stack_was_recorded_is_kept() {
        let (mut existing, _) = previous_setup_record();
        let mut json = serde_json::to_value(
            existing
                .runtime_metadata
                .as_ref()
                .unwrap()
                .previous_setup
                .as_ref()
                .unwrap(),
        )
        .unwrap();
        json.as_object_mut().unwrap().remove("updatePreparedStack");
        let old: alien_core::PreviousSetup = serde_json::from_value(json).unwrap();
        assert!(old.update_prepared_stack.is_none());
        let metadata = existing.runtime_metadata.as_mut().unwrap();
        metadata.previous_setup = Some(old);
        metadata.setup_update_authorization = Some(SetupUpdateAuthorization {
            nonce: "n".into(),
            baseline_frozen_digest: "a".into(),
            target_frozen_digest: "b".into(),
            release_id: "update-release".into(),
            setup_target: "target".into(),
            setup_fingerprint: "new-artifact".into(),
            setup_fingerprint_version: 1,
        });
        let mut b2 = request();
        b2.setup_fingerprint = "b2-artifact".into();
        let metadata = reimport_runtime_metadata(
            &existing,
            &stack("worker", "b2-data"),
            &StackState::new(Platform::Aws),
            "b2-release",
            &b2,
            Default::default(),
        )
        .expect("the second update registers");
        let previous = metadata
            .previous_setup
            .expect("the older step back is kept");
        assert_eq!(previous.setup_fingerprint, "old-artifact");
        assert_eq!(previous.update_setup_fingerprint, "b2-artifact");
    }

    /// The previous setup is accepted after its update was applied and while it is applying, from a
    /// record that carries no setup metadata, and nothing else is.
    #[test]
    fn a_rollback_after_apply_is_recognised_only_for_the_exact_previous_setup() {
        let (existing, rollback) = previous_setup_record();
        assert!(previous_setup_to_restore(&existing, &rollback).is_some());

        // Still applying on the platform: the row lane and release are still the previous ones.
        let mut applying = existing.clone();
        applying.setup_fingerprint = Some("old-artifact".into());
        applying.current_release_id = Some("old-release".into());
        assert!(previous_setup_to_restore(&applying, &rollback).is_some());

        // The update's own artifact is imported, not rolled back to.
        let mut update = rollback.clone();
        update.setup_fingerprint = "new-artifact".into();
        assert!(previous_setup_to_restore(&existing, &update).is_none());

        // A different older setup, a corrected update, another lane or version.
        for (name, edit) in [
            (
                "older",
                (|r: &mut StackImportRequest| r.setup_fingerprint = "older".into())
                    as fn(&mut StackImportRequest),
            ),
            ("target", |r| r.setup_target = "other".into()),
            ("version", |r| r.setup_fingerprint_version = 2),
            ("missing resource", |r| r.resources.clear()),
            ("extra resource", |r| {
                r.resources.push(ImportedResource {
                    id: "files".into(),
                    resource_type: Storage::RESOURCE_TYPE,
                    import_data: serde_json::json!({}),
                })
            }),
        ] {
            let mut other = rollback.clone();
            edit(&mut other);
            assert!(
                previous_setup_to_restore(&existing, &other).is_none(),
                "{name}"
            );
        }

        // The deployment moved on to a later release.
        let mut later = existing.clone();
        later.current_release_id = Some("later-release".into());
        assert!(previous_setup_to_restore(&later, &rollback).is_none());

        // Another setup change since the update replaced the row lane.
        let mut changed = existing.clone();
        changed.setup_fingerprint = Some("third-artifact".into());
        assert!(previous_setup_to_restore(&changed, &rollback).is_none());

        // No record of a previous setup (installs from before it was kept).
        let mut none = existing.clone();
        none.runtime_metadata.as_mut().unwrap().previous_setup = None;
        assert!(previous_setup_to_restore(&none, &rollback).is_none());
    }

    /// An importer whose controller has a record of its own: the way back marks the record it
    /// keeps, and refuses to drop one the previous setup doesn't have.
    struct KeepsItsRecord;

    impl alien_core::import::ResourceImporter for KeepsItsRecord {
        type ImportData = serde_json::Value;

        fn import(
            &self,
            _: serde_json::Value,
            _: &ImportContext<'_>,
        ) -> alien_core::Result<StackResourceState> {
            unreachable!("nothing is imported here")
        }

        fn return_to_previous_setup(
            &self,
            current: StackResourceState,
            previous: Option<StackResourceState>,
        ) -> alien_core::Result<Option<StackResourceState>> {
            let Some(previous) = previous else {
                return Err(AlienError::new(alien_core::ErrorData::GenericError {
                    message: "pool-1 still runs".to_string(),
                }));
            };
            Ok(Some(StackResourceState {
                display_name: previous.display_name,
                ..current
            }))
        }
    }

    /// What a controller recorded since the update survives the way back, and a record that
    /// would be lost refuses it, naming the resource and what still runs.
    #[test]
    fn restoring_the_previous_setup_keeps_what_an_importer_keeps() {
        let mut importers = alien_infra::ImporterRegistry::built_in();
        importers.register(Storage::RESOURCE_TYPE, Platform::Aws, KeepsItsRecord);
        let (mut existing, req) = previous_setup_record();
        let mut current = StackResourceState::new_pending(
            "storage".into(),
            alien_core::Resource::new(Storage::new("data".to_string()).build()),
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        current.status = ResourceStatus::UpdateFailed;
        current.internal_state = Some(serde_json::json!({ "pools": ["pool-0", "pool-1"] }));
        let mut copy = current.clone();
        copy.status = ResourceStatus::Running;
        copy.internal_state = Some(serde_json::json!({ "pools": ["pool-0"] }));
        copy.display_name = Some("from the copy".to_string());
        let mut state = StackState::new(Platform::Aws);
        state.resources.insert("data".into(), current.clone());
        existing.stack_state = Some(state);
        let mut previous = existing
            .runtime_metadata
            .as_ref()
            .unwrap()
            .previous_setup
            .clone()
            .unwrap();
        previous
            .frozen_resources
            .insert("data".into(), serde_json::to_value(&copy).unwrap());

        let (_, restored) =
            restore_previous_setup(&importers, &req, &existing, &previous, "digest".into())
                .unwrap();
        let data = &restored.resources["data"];
        assert_eq!(data.internal_state, current.internal_state);
        assert_eq!(data.status, ResourceStatus::UpdateFailed);
        assert_eq!(data.display_name.as_deref(), Some("from the copy"));

        previous.frozen_resources.clear();
        let error = restore_previous_setup(&importers, &req, &existing, &previous, "digest".into())
            .expect_err("the record of pool-1 would be lost");
        assert_eq!(error.code, "IMPORTED_DEPLOYMENT_CONFLICT");
        assert!(error.message.contains("'data'"), "{error}");
        assert!(error.message.contains("pool-1 still runs"), "{error}");
    }

    #[test]
    fn restoring_the_previous_setup_replaces_the_updates_frozen_state() {
        let (mut existing, req) = previous_setup_record();
        let mut state = StackState::new(Platform::Aws);
        for (id, lifecycle) in [
            ("data", ResourceLifecycle::Frozen),
            ("added", ResourceLifecycle::Frozen),
            ("worker", ResourceLifecycle::Live),
        ] {
            let mut resource = alien_core::StackResourceState::new_pending(
                "storage".into(),
                alien_core::Resource::new(Storage::new(id.to_string()).build()),
                Some(lifecycle),
                Vec::new(),
            );
            resource.status = ResourceStatus::Running;
            state.resources.insert(id.to_string(), resource);
        }
        let mut original = state.resources["data"].clone();
        original.status = ResourceStatus::Provisioning;
        existing
            .runtime_metadata
            .as_mut()
            .unwrap()
            .previous_setup
            .as_mut()
            .unwrap()
            .frozen_resources
            .insert("data".into(), serde_json::to_value(&original).unwrap());
        existing.stack_state = Some(state);
        existing
            .runtime_metadata
            .as_mut()
            .unwrap()
            .pending_prepared_release_id = Some("update-release".into());
        let previous = existing
            .runtime_metadata
            .as_ref()
            .unwrap()
            .previous_setup
            .clone()
            .unwrap();
        let (metadata, restored) = restore_previous_setup(
            &alien_infra::ImporterRegistry::built_in(),
            &req,
            &existing,
            &previous,
            "digest".into(),
        )
        .unwrap();
        assert!(metadata.previous_setup.as_ref().is_some_and(|p| p.restored));
        assert!(metadata.pending_prepared_release_id.is_none());
        assert_eq!(
            metadata.prepared_stack.as_ref(),
            Some(&previous.prepared_stack)
        );
        assert!(!restored.resources.contains_key("added"));
        assert!(restored.resources.contains_key("worker"));
        assert_eq!(
            restored.resources["data"].status,
            ResourceStatus::Provisioning
        );
    }

    #[test]
    fn setup_repair_accepts_only_terminal_non_deletion_states() {
        for status in [
            "preflights-failed",
            "initial-setup-failed",
            "provisioning-failed",
            "running",
            "refresh-failed",
            "update-failed",
        ] {
            assert!(
                is_stable_setup_repair_state(status),
                "{status} must remain repairable by its owning setup tool"
            );
        }

        for status in [
            "pending",
            "initial-setup",
            "provisioning",
            "waiting-for-machines",
            "update-pending",
            "updating",
            "delete-pending",
            "deleting",
            "delete-failed",
            "teardown-required",
            "teardown-failed",
            "deleted",
            "error",
        ] {
            assert!(
                !is_stable_setup_repair_state(status),
                "{status} must not accept a concurrent setup repair"
            );
        }
    }

    #[test]
    fn a_setup_record_without_account_resources_records_its_bound_account() {
        let mut req = request();
        req.region = "us-east-1".to_string();
        req.setup_metadata = Some(serde_json::json!({
            "setupRecord": "s3://bucket/setup/dep/intent.json",
            "region": "us-east-1",
            "accountId": "123456789012",
        }));
        assert_eq!(
            infer_import_environment_info(&req),
            Some(EnvironmentInfo::Aws(AwsEnvironmentInfo {
                account_id: "123456789012".to_string(),
                region: "us-east-1".to_string(),
            }))
        );

        req.platform = Platform::Gcp;
        req.setup_metadata = Some(serde_json::json!({ "accountId": "my-project" }));
        assert_eq!(
            infer_import_environment_info(&req),
            Some(EnvironmentInfo::Gcp(GcpEnvironmentInfo {
                project_number: String::new(),
                project_id: "my-project".to_string(),
                region: "us-east-1".to_string(),
            }))
        );
    }

    #[test]
    fn setup_registration_replay_is_exact_for_the_same_operation_and_payload() {
        let mut req = request();
        req.setup_metadata = Some(serde_json::json!({
            SETUP_REGISTRATION_OPERATION_ID: "operation-1",
        }));
        let metadata = setup_metadata_for_persistence(&req).expect("metadata should hash");

        assert_eq!(
            setup_registration_replay(&metadata, &metadata),
            SetupRegistrationReplay::Exact
        );
    }

    /// A re-register that only flips a gate answer changes nothing else in
    /// the payload; without the input-values clause the deployment never
    /// reconciles and the toggle silently does nothing.
    #[test]
    fn an_input_only_edit_schedules_reconciliation() {
        let prepared = stack("live-worker", "frozen-storage");
        let existing = record(prepared);
        let mut req = request();
        req.stack_settings = existing.stack_settings.clone().unwrap();
        let runtime_metadata = existing.runtime_metadata.clone().unwrap();
        let imported_state = StackState::new(Platform::Aws);

        assert!(!import_changes_deployment(
            &existing,
            &imported_state,
            &None,
            &runtime_metadata,
            "release",
            &req,
        ));

        req.input_values
            .insert("enableAnalytics".to_string(), serde_json::json!(false));
        assert!(import_changes_deployment(
            &existing,
            &imported_state,
            &None,
            &runtime_metadata,
            "release",
            &req,
        ));
    }

    #[test]
    fn idempotent_import_requires_every_persisted_setup_field_to_match() {
        let prepared = stack("live-worker", "frozen-storage");
        let existing = record(prepared);
        let mut req = request();
        req.stack_settings = existing.stack_settings.clone().unwrap();
        let imported_state = existing.stack_state.clone().unwrap();

        assert!(is_idempotent_import(
            &existing,
            &imported_state,
            "release",
            &req,
        ));

        req.setup_target = "different-target".to_string();
        assert!(!is_idempotent_import(
            &existing,
            &imported_state,
            "release",
            &req,
        ));
        req.setup_target = "target".to_string();

        req.setup_fingerprint_version = 2;
        assert!(!is_idempotent_import(
            &existing,
            &imported_state,
            "release",
            &req,
        ));
        req.setup_fingerprint_version = 1;

        req.stack_settings.telemetry = alien_core::TelemetryMode::Off;
        assert!(!is_idempotent_import(
            &existing,
            &imported_state,
            "release",
            &req,
        ));

        req.stack_settings = existing.stack_settings.clone().unwrap();
        let mut existing_with_environment = existing;
        existing_with_environment.environment_info =
            Some(EnvironmentInfo::Aws(AwsEnvironmentInfo {
                account_id: "123456789012".to_string(),
                region: "region".to_string(),
            }));
        assert!(!is_idempotent_import(
            &existing_with_environment,
            &imported_state,
            "release",
            &req,
        ));
    }

    #[test]
    fn setup_registration_replay_conflicts_when_the_payload_changes() {
        let mut original = request();
        original.setup_metadata = Some(serde_json::json!({
            SETUP_REGISTRATION_OPERATION_ID: "operation-1",
        }));
        let original_metadata =
            setup_metadata_for_persistence(&original).expect("metadata should hash");
        let mut changed = original;
        changed.resource_prefix = "different-prefix".to_string();
        let changed_metadata =
            setup_metadata_for_persistence(&changed).expect("metadata should hash");

        assert_eq!(
            setup_registration_replay(&original_metadata, &changed_metadata),
            SetupRegistrationReplay::Conflict
        );
    }

    #[test]
    fn setup_registration_replay_ignores_a_different_operation() {
        let mut original = request();
        original.setup_metadata = Some(serde_json::json!({
            SETUP_REGISTRATION_OPERATION_ID: "operation-1",
        }));
        let original_metadata =
            setup_metadata_for_persistence(&original).expect("metadata should hash");
        let mut next = original;
        next.setup_metadata = Some(serde_json::json!({
            SETUP_REGISTRATION_OPERATION_ID: "operation-2",
        }));
        let next_metadata = setup_metadata_for_persistence(&next).expect("metadata should hash");

        assert_eq!(
            setup_registration_replay(&original_metadata, &next_metadata),
            SetupRegistrationReplay::None
        );
    }

    #[test]
    fn no_op_and_live_only_reimports_do_not_mint_setup_authority() {
        let baseline = stack("live-a", "frozen");
        for target in [baseline.clone(), stack("live-b", "frozen")] {
            let metadata = reimport_runtime_metadata(
                &record(baseline.clone()),
                &target,
                &StackState::new(Platform::Aws),
                "release",
                &request(),
                Default::default(),
            )
            .expect("stable setup import should succeed");

            assert!(metadata.setup_update_authorization.is_none());
            assert_eq!(
                metadata.last_synced_env_vars_hash.as_deref(),
                Some("env-hash")
            );
            assert!(metadata.registry_access_granted);
        }
    }

    #[test]
    fn permission_only_reimport_mints_exact_setup_authority() {
        let baseline = stack("live", "frozen");
        let mut target = baseline.clone();
        target.permissions.management = alien_core::permissions::ManagementPermissions::Extend(
            alien_core::permissions::PermissionProfile::new()
                .resource("database", ["postgres/key-recovery"]),
        );
        let metadata = reimport_runtime_metadata(
            &record(baseline.clone()),
            &target,
            &StackState::new(Platform::Aws),
            "release",
            &request(),
            Default::default(),
        )
        .expect("setup may install a new scoped grant");
        let authority = metadata
            .setup_update_authorization
            .expect("permission update authority");
        assert_eq!(baseline.setup_owned_digest(), target.setup_owned_digest());
        assert_ne!(
            authority.baseline_frozen_digest,
            authority.target_frozen_digest
        );
        assert_eq!(
            authority.baseline_frozen_digest,
            baseline.setup_update_digest()
        );
        assert_eq!(authority.target_frozen_digest, target.setup_update_digest());
        assert_eq!(metadata.prepared_stack, Some(baseline));
    }

    /// Automatic setup is direct setup, so its runtime cannot apply a wider management grant.
    /// A CloudFormation or Terraform rerun that installs one must hand the runtime the same
    /// exact authorization an imported setup gets, on every cloud.
    #[test]
    fn automatic_aws_reimport_mints_setup_authority_for_a_management_change() {
        let baseline = stack("live", "frozen");
        let mut widened = baseline.clone();
        widened.permissions.management = alien_core::permissions::ManagementPermissions::Extend(
            alien_core::permissions::PermissionProfile::new().global(["storage/data-read"]),
        );
        let mut existing = record(baseline.clone());
        let runtime_metadata = existing
            .runtime_metadata
            .as_mut()
            .expect("runtime metadata");
        runtime_metadata.automatic_setup = true;
        runtime_metadata.initial_setup_authority = alien_core::InitialSetupAuthority::DirectSetup;

        let unchanged = reimport_runtime_metadata(
            &existing,
            &baseline,
            &StackState::new(Platform::Aws),
            "release",
            &request(),
            Default::default(),
        )
        .expect("an unchanged automatic rerun should succeed");
        assert!(unchanged.setup_update_authorization.is_none());

        let metadata = reimport_runtime_metadata(
            &existing,
            &widened,
            &StackState::new(Platform::Aws),
            "release",
            &request(),
            Default::default(),
        )
        .expect("an automatic rerun may install a wider management grant");
        let authorization = metadata
            .setup_update_authorization
            .expect("a management change should mint setup authority");
        assert_eq!(
            authorization.baseline_frozen_digest,
            baseline.setup_update_digest()
        );
        assert_eq!(
            authorization.target_frozen_digest,
            widened.setup_update_digest()
        );
        assert_eq!(authorization.release_id, "release");
        assert_eq!(authorization.setup_target, "target");
        assert!(metadata.automatic_setup);
        assert_eq!(
            metadata.initial_setup_authority,
            alien_core::InitialSetupAuthority::DirectSetup
        );
        assert_eq!(metadata.prepared_stack, Some(baseline));
    }

    #[test]
    fn frozen_reimport_mints_exact_authority_without_losing_runtime_metadata() {
        let baseline = stack("live", "frozen-a");
        let target = stack("live", "frozen-b");
        let metadata = reimport_runtime_metadata(
            &record(baseline.clone()),
            &target,
            &StackState::new(Platform::Aws),
            "release",
            &request(),
            Default::default(),
        )
        .expect("setup-owned update should succeed");
        let authorization = metadata
            .setup_update_authorization
            .expect("frozen change should mint setup authority");

        assert_eq!(
            authorization.baseline_frozen_digest,
            baseline.setup_update_digest()
        );
        assert_eq!(
            authorization.target_frozen_digest,
            target.setup_update_digest()
        );
        assert_eq!(authorization.release_id, "release");
        assert_eq!(
            metadata.last_synced_env_vars_hash.as_deref(),
            Some("env-hash")
        );
        assert!(metadata.registry_access_granted);
    }

    /// The Live sandbox's image belongs to the runtime, so only its setup inputs may mint setup
    /// authority: a rerun after a repository or egress change carries one, a tag or bundle none.
    #[test]
    fn a_live_sandbox_setup_input_change_mints_setup_authority() {
        let with = |bundle: &str, private_base_image: &str, egress: alien_core::SandboxEgress| {
            let sandbox = alien_core::Sandbox::new("agents".to_string())
                .code(alien_core::SandboxCode::Image {
                    image: bundle.to_string(),
                    bundled_from: None,
                })
                .private_base_image(private_base_image.to_string())
                .egress(egress)
                .lifecycle(alien_core::SandboxLifecyclePolicy {
                    max_lifetime_seconds: None,
                    idle_pause_seconds: None,
                    ..Default::default()
                })
                .build();
            let network = alien_core::Network::new("net".to_string())
                .settings(alien_core::NetworkSettings::Create {
                    cidr: Some("10.0.0.0/16".to_string()),
                    availability_zones: 2,
                })
                .build();
            let mut stack = stack("live", "frozen");
            for (id, config, lifecycle) in [
                (
                    "net",
                    alien_core::Resource::new(network),
                    ResourceLifecycle::Frozen,
                ),
                (
                    "agents",
                    alien_core::Resource::new(sandbox),
                    ResourceLifecycle::Live,
                ),
            ] {
                stack.resources.insert(
                    id.to_string(),
                    alien_core::ResourceEntry {
                        config,
                        lifecycle,
                        dependencies: Vec::new(),
                        display_name: None,
                        description: None,
                        remote_access: false,
                        enabled_when: None,
                    },
                );
            }
            stack
        };
        const V1: &str = "s3://bucket/sandbox-bundle/v1/bundle.zip";
        const BASE_A: &str = "123456789012.dkr.ecr.us-east-1.amazonaws.com/team/base-a:1";
        let baseline = with(V1, BASE_A, alien_core::SandboxEgress::Internet);
        let reimport = |target: Stack| {
            reimport_runtime_metadata(
                &record(baseline.clone()),
                &target,
                &StackState::new(Platform::Aws),
                "release",
                &request(),
                Default::default(),
            )
            .expect("reimport should succeed")
            .setup_update_authorization
        };

        for setup_owned in [
            with(
                "s3://bucket/other-prefix/v1/bundle.zip",
                BASE_A,
                alien_core::SandboxEgress::Internet,
            ),
            with(V1, BASE_A, alien_core::SandboxEgress::None),
        ] {
            assert!(reimport(setup_owned).is_some());
        }
        // A Live sandbox builds each release from the store and repository its setup granted, so
        // neither moving is a setup change.
        for runtime_owned in [
            with(
                "s3://bucket/sandbox-bundle/v2/bundle.zip",
                "123456789012.dkr.ecr.us-east-1.amazonaws.com/team/base-a:2",
                alien_core::SandboxEgress::Internet,
            ),
            with(
                "s3://other-bucket/sandbox-bundle/v1/bundle.zip",
                "123456789012.dkr.ecr.us-east-1.amazonaws.com/team/base-b:1",
                alien_core::SandboxEgress::Internet,
            ),
        ] {
            assert!(reimport(runtime_owned).is_none());
        }
    }

    #[test]
    fn reimport_preserves_live_state_without_resurrecting_removed_frozen_state() {
        let target = stack("live", "frozen-new");
        let mut existing = StackState::new(Platform::Aws);
        for resource_id in ["live", "frozen-old"] {
            existing.resources.insert(
                resource_id.to_string(),
                StackResourceState::new_pending(
                    if resource_id == "live" {
                        Worker::RESOURCE_TYPE.to_string()
                    } else {
                        Storage::RESOURCE_TYPE.to_string()
                    },
                    target
                        .resources
                        .get(if resource_id == "live" {
                            "live"
                        } else {
                            "frozen-new"
                        })
                        .unwrap()
                        .config
                        .clone(),
                    Some(if resource_id == "live" {
                        ResourceLifecycle::Live
                    } else {
                        ResourceLifecycle::Frozen
                    }),
                    vec![],
                ),
            );
        }
        let mut imported = StackState::new(Platform::Aws);

        preserve_live_runtime_state(&target, &existing, &mut imported);

        assert!(imported.resources.contains_key("live"));
        assert!(
            !imported.resources.contains_key("frozen-old"),
            "an omitted setup-owned resource must remain removed"
        );
    }
}

#[cfg(test)]
mod root_cause_tests {
    use super::*;
    use alien_error::{AlienError, GenericError};

    #[test]
    fn the_innermost_message_is_what_the_installer_sees() {
        let inner = AlienError::new(GenericError {
            message: "Pool 'general' machine 'm7g.large' cannot fit one replica".to_string(),
        });
        let wrapped = AlienError::new(GenericError {
            message: "Mutation execution failed".to_string(),
        });
        let mut wrapped = wrapped;
        wrapped.source = Some(Box::new(inner));
        assert_eq!(
            root_cause_message(&wrapped),
            "Pool 'general' machine 'm7g.large' cannot fit one replica"
        );
        let alone = AlienError::new(GenericError {
            message: "No cause".to_string(),
        });
        assert_eq!(root_cause_message(&alone), "No cause");
    }
}

#[cfg(test)]
mod first_setup_marker_tests {
    use super::*;

    #[test]
    fn a_registered_import_is_marked_for_first_setup_machine_selection() {
        let metadata =
            import_runtime_metadata(&Stack::new("s".to_string()).build(), Default::default());
        assert!(metadata.first_setup_machines_unselected);
    }
}

#[cfg(test)]
mod imported_cluster_namespace_tests {
    use super::*;
    use alien_core::{
        ImportedResource, KubernetesClusterOwnership, KubernetesClusterSettings, KubernetesSettings,
    };

    fn settings() -> StackSettings {
        StackSettings {
            kubernetes: Some(KubernetesSettings {
                cluster: Some(KubernetesClusterSettings {
                    ownership: KubernetesClusterOwnership::Existing,
                    namespace: None,
                    cloud: None,
                }),
                exposure: None,
            }),
            ..Default::default()
        }
    }

    fn request(import_data: serde_json::Value) -> StackImportRequest {
        let mut req: StackImportRequest = serde_json::from_value(serde_json::json!({
            "setupImportFormatVersion": alien_core::import::CURRENT_SETUP_IMPORT_FORMAT_VERSION,
            "deploymentGroupToken": "",
            "deploymentName": "d",
            "resourcePrefix": "d",
            "platform": "aws",
            "region": "r",
            "setupTarget": "t",
            "setupFingerprint": "f",
            "setupFingerprintVersion": 1,
            "stackSettings": {},
            "inputValues": {},
            "resources": []
        }))
        .unwrap();
        req.resources.push(ImportedResource {
            id: "kubernetes".to_string(),
            resource_type: alien_core::KubernetesCluster::RESOURCE_TYPE,
            import_data,
        });
        req
    }

    fn namespace_of(settings: &StackSettings) -> Option<String> {
        settings
            .kubernetes
            .as_ref()?
            .cluster
            .as_ref()?
            .namespace
            .clone()
    }

    #[test]
    fn only_the_namespace_is_read_from_the_cluster_data() {
        let req = request(serde_json::json!({ "namespace": "alien-e2e" }));
        let out = settings_with_imported_cluster_namespace(&req, &settings()).unwrap();
        assert_eq!(namespace_of(&out).as_deref(), Some("alien-e2e"));
    }

    #[test]
    fn missing_namespace_keeps_the_settings() {
        let req = request(serde_json::json!({}));
        let out = settings_with_imported_cluster_namespace(&req, &settings()).unwrap();
        assert_eq!(namespace_of(&out), None);
    }

    #[test]
    fn a_namespace_that_is_not_a_string_is_refused() {
        let req = request(serde_json::json!({ "namespace": 7 }));
        assert!(settings_with_imported_cluster_namespace(&req, &settings()).is_err());
    }
}

#[cfg(test)]
mod registration_parity_tests;

#[cfg(test)]
mod azure_first_setup_compute;
