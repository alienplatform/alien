//! Deployment REST API endpoints.

use axum::{
    extract::{Path, State},
    http::{request::Parts, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};

use alien_core::{
    import::ImportSourceKind, is_valid_resource_prefix, ContainerOutputs, DaemonOutputs,
    DeploymentModel, EnvironmentVariable, Platform, PublicEndpointOutput, StackSettings,
    StackState, WorkerOutputs, RESOURCE_PREFIX_ERROR_MESSAGE,
};

use crate::error::ErrorData;
use crate::ids;
use crate::traits::{
    CreateDeploymentParams, CreateTokenParams, DeploymentFilter, DeploymentRecord,
    DeploymentRouting, TokenType, DEFAULT_CHANNEL,
};

use super::{auth, AppState};

// --- Request / Response types ---

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreateDeploymentRequest {
    pub name: String,
    pub platform: Platform,
    /// Base cloud for a Kubernetes installation; omitted for cloud-native targets.
    #[serde(default)]
    pub base_platform: Option<Platform>,
    pub deployment_group_id: Option<String>,
    /// Reserve an installation before an external setup package creates resources.
    #[serde(default)]
    pub setup_handoff: SetupHandoff,
    #[serde(default)]
    pub setup_method: Option<String>,
    #[serde(default)]
    pub pinned_release_id: Option<String>,
    #[serde(default)]
    pub stack_settings: Option<StackSettings>,
    #[serde(default)]
    pub environment_variables: Option<Vec<EnvironmentVariable>>,
    #[serde(default)]
    pub resource_prefix: Option<String>,
    /// Stack input values, by input name. Stored with the deployment and read by every
    /// deployment step, like the values a setup collects.
    #[serde(default)]
    pub input_values: std::collections::HashMap<String, serde_json::Value>,
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum SetupHandoff {
    #[default]
    Immediate,
    AwaitRegistration,
}

/// Replace the saved quota warning overrides. An empty list explicitly clears them.
#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetQuotaWarningOverridesRequest {
    pub quota_warning_overrides: Vec<String>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreateDeploymentResponse {
    pub deployment: DeploymentResponse,
    pub deployment_model: DeploymentModel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeploymentResponse {
    pub id: String,
    pub name: String,
    pub platform: Platform,
    pub status: String,
    pub deployment_group_id: String,
    /// State protocol stored on this deployment and required by its runtime.
    pub deployment_protocol_version: u32,
    /// Required by the platform-SDK Deployment schema. Standalone is
    /// single-tenant; reuse the same synthetic project id used in the
    /// deployment-groups route.
    pub project_id: String,
    /// Required by the platform-SDK Deployment schema.
    pub workspace_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_settings: Option<serde_json::Value>,
    /// Whether the deployment's setup pins a signing fingerprint, so it runs
    /// only signed releases. Only the install's own verification proves it.
    /// Absent from older managers, which have no protected deployments;
    /// a protected install refuses unsigned releases whatever this says, so
    /// reading it as false can't skip a signature.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(default = false))]
    pub protected: bool,
    /// The fingerprint the deployment's setup pins.
    pub signing_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_state: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment_info: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_metadata: Option<serde_json::Value>,
    /// Version of the Operator that last reported this deployment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operator_version: Option<String>,
    /// Whether that Operator is older than the Operator this manager's charts
    /// install, so the next chart version would upgrade it. Absent when the
    /// Operator version is unknown, isn't a release version, or this manager
    /// serves no charts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operator_behind_target: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_release_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_release_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import_source: Option<ImportSourceKind>,
    pub retry_requested: bool,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_group: Option<DeploymentGroupMinimal>,
}

#[derive(Debug, Serialize, Clone)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeploymentGroupMinimal {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListDeploymentsResponse {
    pub items: Vec<DeploymentResponse>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListDeploymentsQuery {
    pub deployment_group_id: Option<String>,
    pub name: Option<String>,
    #[serde(default)]
    pub include: Vec<String>,
}

// Custom extractor for repeated query params like ?include[]=a&include[]=b
impl<S: Send + Sync> axum::extract::FromRequestParts<S> for ListDeploymentsQuery {
    type Rejection = (StatusCode, String);

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let query_string = parts.uri.query().unwrap_or("");
        let mut deployment_group_id: Option<String> = None;
        let mut name: Option<String> = None;
        let mut include: Vec<String> = Vec::new();

        for (key, value) in form_urlencoded::parse(query_string.as_bytes()) {
            match key.as_ref() {
                "deploymentGroupId" => deployment_group_id = Some(value.into_owned()),
                "name" => name = Some(value.into_owned()),
                "include" | "include[]" => include.push(value.into_owned()),
                _ => {}
            }
        }

        Ok(ListDeploymentsQuery {
            deployment_group_id,
            name,
            include,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub enum DeleteDeploymentAction {
    /// Legacy ambiguous action; rejected before scheduling deletion.
    Cleanup,
    Retain,
    Erase,
    Detach,
    Forget,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeleteDeploymentRequest {
    pub action: DeleteDeploymentAction,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeleteDeploymentResponse {
    /// Accepted deletion action.
    pub action: DeleteDeploymentAction,
    /// Whether the caller must continue deleting setup-owned resources.
    pub cleanup_required: Option<bool>,
    /// Human-readable summary of the accepted operation.
    pub message: String,
}

fn cleanup_delete_response(
    action: DeleteDeploymentAction,
    deployment_status: &str,
    cleanup_required: bool,
) -> DeleteDeploymentResponse {
    let message = match deployment_status {
        "retention-required" | "retained" => {
            "Durable data retained; complete access revocation with the supported setup workflow"
        }
        "teardown-required" => "Runtime cleanup complete; setup teardown required",
        "teardown-failed" => "Setup teardown failed; retry setup teardown with setup credentials",
        _ if cleanup_required => "Deployment deletion accepted",
        _ => "Deployment deleted",
    };

    DeleteDeploymentResponse {
        action,
        cleanup_required: Some(cleanup_required),
        message: message.to_string(),
    }
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeploymentInfoResponse {
    pub commands: CommandsInfo,
    pub resources: std::collections::HashMap<String, ResourceEntry>,
    pub status: String,
    pub platform: Platform,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct CommandsInfo {
    pub url: String,
    pub deployment_id: String,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ResourceEntry {
    pub resource_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub public_endpoints: std::collections::HashMap<String, PublicEndpointOutput>,
}

fn representative_public_url(
    endpoints: &std::collections::HashMap<String, PublicEndpointOutput>,
) -> Option<String> {
    endpoints
        .get("api")
        .map(|endpoint| endpoint.url.clone())
        .or_else(|| {
            endpoints
                .iter()
                .min_by(|(left, _), (right, _)| left.cmp(right))
                .map(|(_, endpoint)| endpoint.url.clone())
        })
}

/// A group id as given, or the id of the one group with that name. A value that is neither is
/// returned unchanged, so the filter matches nothing, as before.
async fn resolve_deployment_group_id(
    state: &AppState,
    subject: &crate::auth::Subject,
    id_or_name: String,
) -> Result<String, alien_error::AlienError> {
    if state
        .deployment_store
        .get_deployment_group(subject, &id_or_name)
        .await?
        .is_some()
    {
        return Ok(id_or_name);
    }
    let mut named = state
        .deployment_store
        .list_deployment_groups(subject)
        .await?
        .into_iter()
        .filter(|group| group.name == id_or_name);
    match (named.next(), named.next()) {
        (Some(group), None) => Ok(group.id),
        (Some(_), Some(_)) => Err(ErrorData::bad_request(format!(
            "More than one deployment group is named '{id_or_name}'; filter by its ID"
        ))
        .into_generic()),
        (None, _) => Ok(id_or_name),
    }
}

// --- Router ---

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/deployments",
            post(create_deployment).get(list_deployments),
        )
        .route("/v1/deployments/{id}", get(get_deployment))
        .route("/v1/deployments/{id}/delete", post(delete_deployment))
        .route("/v1/deployments/{id}/info", get(get_deployment_info))
        .route("/v1/deployments/{id}/retry", post(retry_deployment))
        .route(
            "/v1/deployments/{id}/quota-warning-overrides",
            patch(set_quota_warning_overrides),
        )
        .route("/v1/deployments/{id}/redeploy", post(redeploy))
}

// --- Helpers ---

fn signing_fingerprint(r: &DeploymentRecord) -> Option<String> {
    r.stack_settings
        .as_ref()
        .and_then(|settings| settings.signing.as_ref())
        .map(|signing| signing.fingerprint.clone())
}

/// Fill in `operator_behind_target` from the Operator image this manager's
/// charts install.
fn with_operator_signal(
    mut response: DeploymentResponse,
    charts: Option<&super::charts::ChartSettings>,
) -> DeploymentResponse {
    response.operator_behind_target = charts
        .zip(response.operator_version.as_deref())
        .and_then(|(charts, version)| charts.operator_behind_target(version));
    response
}

fn record_to_response(
    r: &DeploymentRecord,
    deployment_group: Option<DeploymentGroupMinimal>,
) -> DeploymentResponse {
    DeploymentResponse {
        id: r.id.clone(),
        name: r.name.clone(),
        platform: r.platform.clone(),
        // Cached clients must not offer raw setup destroy for legacy retained data.
        status: if matches!(r.status.as_str(), "teardown-required" | "teardown-failed")
            && r.runtime_metadata
                .as_ref()
                .map(|m| m.deletion_policy)
                .unwrap_or_default()
                != alien_core::DeletionPolicy::Erase
        {
            "retention-required".to_string()
        } else {
            r.status.clone()
        },
        deployment_group_id: r.deployment_group_id.clone(),
        deployment_protocol_version: r.deployment_protocol_version,
        project_id: "prj_standalone000000000000000000".to_string(),
        workspace_id: "ws_standalone00000000000000".to_string(),
        stack_settings: r
            .stack_settings
            .as_ref()
            .map(|s| serde_json::to_value(s).unwrap_or_default()),
        protected: signing_fingerprint(r).is_some(),
        signing_fingerprint: signing_fingerprint(r),
        stack_state: r
            .stack_state
            .as_ref()
            .map(|s| serde_json::to_value(s).unwrap_or_default()),
        environment_info: r
            .environment_info
            .as_ref()
            .map(|e| serde_json::to_value(e).unwrap_or_default()),
        runtime_metadata: r
            .runtime_metadata
            .as_ref()
            .map(|m| serde_json::to_value(m).unwrap_or_default()),
        operator_version: r
            .runtime_metadata
            .as_ref()
            .and_then(|metadata| metadata.operator_version.clone()),
        operator_behind_target: None,
        current_release_id: r.current_release_id.clone(),
        desired_release_id: r.desired_release_id.clone(),
        import_source: r.import_source,
        // Acquisition consumes the queue bit before reconciliation commits its result.
        // Local clients must still see that failed checkpoint as an in-flight retry.
        // RefreshFailed is excluded: heartbeats lock it without any retry request.
        retry_requested: r.retry_requested
            || (r.platform == Platform::Local
                && r.locked_by.is_some()
                && matches!(
                    r.status.as_str(),
                    "preflights-failed"
                        | "initial-setup-failed"
                        | "provisioning-failed"
                        | "update-failed"
                )),
        created_at: r.created_at.to_rfc3339(),
        // Platform SDK requires `updatedAt`. Fall back to created_at when
        // no update has happened yet.
        updated_at: Some(
            r.updated_at
                .map(|u| u.to_rfc3339())
                .unwrap_or_else(|| r.created_at.to_rfc3339()),
        ),
        error: r.error.clone(),
        deployment_group,
    }
}

pub(crate) fn required_deployment_model_for_platform(
    platform: Platform,
) -> Option<DeploymentModel> {
    match platform {
        Platform::Aws | Platform::Gcp | Platform::Azure | Platform::Machines | Platform::Test => {
            Some(DeploymentModel::Push)
        }
        Platform::Kubernetes => Some(DeploymentModel::Pull),
        Platform::Local => None,
    }
}

pub(crate) fn deployment_model_for_record(record: &DeploymentRecord) -> DeploymentModel {
    record
        .stack_settings
        .as_ref()
        .map(|settings| settings.deployment_model)
        .unwrap_or(DeploymentModel::Push)
}

fn deployment_model_name(model: DeploymentModel) -> &'static str {
    match model {
        DeploymentModel::Push => "push",
        DeploymentModel::Pull => "pull",
    }
}

/// Refuses a non-empty list the manager's controllers would not apply.
pub(crate) fn refuse_unenforced_source_ranges(
    stack_settings: &StackSettings,
    enforces_endpoint_source_ranges: bool,
) -> Result<(), alien_error::AlienError<ErrorData>> {
    if !stack_settings.endpoint_source_ranges.is_empty() && !enforces_endpoint_source_ranges {
        return Err(ErrorData::bad_request(
            "This manager does not enforce endpointSourceRanges, so the list would be saved \
             while the endpoints stay open to everyone. Remove endpointSourceRanges or use a \
             manager that supports it",
        ));
    }
    Ok(())
}

pub(crate) fn stack_settings_for_platform(
    platform: Platform,
    stack_settings: Option<StackSettings>,
    enforces_endpoint_source_ranges: bool,
) -> Result<StackSettings, alien_error::AlienError<ErrorData>> {
    let mut stack_settings = stack_settings.unwrap_or_default();
    stack_settings
        .validate_endpoint_source_ranges()
        .map_err(ErrorData::bad_request)?;
    refuse_unenforced_source_ranges(&stack_settings, enforces_endpoint_source_ranges)?;
    if stack_settings.airgapped && platform != Platform::Kubernetes {
        return Err(ErrorData::bad_request(
            "Air-gapped delivery requires Kubernetes",
        ));
    }
    let Some(expected) = required_deployment_model_for_platform(platform) else {
        return Ok(stack_settings);
    };

    if expected == DeploymentModel::Push && stack_settings.deployment_model != expected {
        return Err(ErrorData::bad_request(format!(
            "{} deployments must use deploymentModel '{}', received '{}'",
            platform.as_str(),
            deployment_model_name(expected),
            deployment_model_name(stack_settings.deployment_model),
        )));
    }

    stack_settings.deployment_model = expected;
    Ok(stack_settings)
}

// --- Handlers ---

/// Every handler in this file runs `auth::require_auth(&state, &headers)`
/// and then threads `&subject` into the `DeploymentStore` calls. Embedders
/// that proxy to an upstream API can use the subject's `bearer_token` for
/// passthrough; single-tenant impls ignore it. See the trait doc on
/// [`DeploymentStore`] for the full convention.
///
/// `POST /v1/deployments` — Inbound: workspace / project / dg bearer (or
/// authenticated user). Deployment-scoped tokens cannot create deployments.
#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/deployments",
    tag = "deployments",
    request_body = CreateDeploymentRequest,
    responses(
        (status = 201, description = "Deployment created", body = CreateDeploymentResponse),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
    )
))]
async fn create_deployment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateDeploymentRequest>,
) -> Response {
    let subject = match auth::require_auth(&state, &headers).await {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };

    if let Err(error) =
        super::sync::validate_kubernetes_base_platform(req.platform, req.base_platform)
    {
        return error.into_response();
    }

    if let Some(settings) = &req.stack_settings {
        if let Err(error) = alien_preflights::quotas::validate_warning_overrides(
            req.platform,
            &settings.quota_warning_overrides,
        ) {
            return error.into_response();
        }
    }

    // Determine deployment group from the subject's scope or the explicit
    // request body. DG-scoped subjects use their own group; workspace/project
    // scopes accept the body's `deployment_group_id` (or auto-select the
    // first available one); deployment-scoped subjects can't create.
    let deployment_group_id = match &subject.scope {
        crate::auth::Scope::DeploymentGroup {
            deployment_group_id,
            ..
        } => deployment_group_id.clone(),
        crate::auth::Scope::Workspace | crate::auth::Scope::Project { .. } => {
            match &req.deployment_group_id {
                Some(id) => id.clone(),
                None => match state
                    .deployment_store
                    .list_deployment_groups(&subject)
                    .await
                {
                    Ok(groups) if !groups.is_empty() => groups[0].id.clone(),
                    Ok(_) => {
                        return ErrorData::bad_request(
                            "No deployment groups exist. Create one first.",
                        )
                        .into_response();
                    }
                    Err(e) => return e.into_response(),
                },
            }
        }
        crate::auth::Scope::Deployment { .. } => {
            return ErrorData::forbidden("Deployment tokens cannot create deployments")
                .into_response();
        }
        crate::auth::Scope::Commands { .. } => {
            return ErrorData::forbidden("Command credentials cannot create deployments")
                .into_response();
        }
        crate::auth::Scope::RemoteBindings { .. } => {
            return ErrorData::forbidden("Remote bindings credentials cannot create deployments")
                .into_response();
        }
        crate::auth::Scope::Telemetry { .. } => {
            return ErrorData::forbidden("Telemetry credentials cannot create deployments")
                .into_response();
        }
    };

    // Verify deployment group exists
    let dg = match state
        .deployment_store
        .get_deployment_group(&subject, &deployment_group_id)
        .await
    {
        Ok(Some(dg)) => dg,
        Ok(None) => return ErrorData::not_found_group(&deployment_group_id).into_response(),
        Err(e) => return e.into_response(),
    };

    let create_ctx = crate::auth::DeploymentCreateCtx {
        workspace_id: &dg.workspace_id,
        project_id: &dg.project_id,
        deployment_group_id: Some(&deployment_group_id),
    };
    if !state.authz.can_create_deployment(&subject, create_ctx) {
        return ErrorData::forbidden("Cannot create deployment in this group").into_response();
    }

    let awaits_registration = req.setup_handoff == SetupHandoff::AwaitRegistration;
    let import_source = if awaits_registration {
        match req.setup_method.as_deref() {
            Some("terraform") => Some(ImportSourceKind::Terraform),
            Some("cloudformation") if req.platform == Platform::Aws => {
                Some(ImportSourceKind::CloudFormation)
            }
            _ => return ErrorData::bad_request(
                "Setup reservation requires a supported Terraform or CloudFormation setup method",
            )
            .into_response(),
        }
    } else {
        None
    };
    let existing_reservation = if awaits_registration {
        match state
            .deployment_store
            .get_deployment_by_name(&subject, &deployment_group_id, &req.name)
            .await
        {
            Ok(value) => value,
            Err(error) => return error.into_response(),
        }
    } else {
        None
    };
    // An exact reservation replay does not consume another deployment slot.
    if existing_reservation.is_none() {
        if dg.deployment_count >= dg.max_deployments {
            return alien_error::AlienError::new(ErrorData::MaxDeploymentsReached {
                deployment_group_id: deployment_group_id.clone(),
                max_deployments: dg.max_deployments,
            })
            .into_response();
        }
    }

    // Start at the release the default channel points at (the latest
    // release on a manager without channels).
    let reserved_release_id = existing_reservation
        .as_ref()
        .and_then(|record| record.setup_metadata.as_ref())
        .and_then(|metadata| metadata.get("setupReservation"))
        .and_then(|reservation| reservation.get("releaseId"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let selected_release_id = req
        .pinned_release_id
        .as_deref()
        .or(reserved_release_id.as_deref());
    let starting_release = match selected_release_id {
        Some(id) => match state.release_store.get_release(&subject, id).await {
            Ok(Some(release)) => Some(release),
            Ok(None) => return ErrorData::not_found_release(id).into_response(),
            Err(error) => return error.into_response(),
        },
        None => match super::channels::release_for_deployment(&state, &subject, None).await {
            Ok(release) => release,
            Err(error) => return error.into_response(),
        },
    };
    if awaits_registration && starting_release.is_none() {
        return ErrorData::bad_request("Publish a release before reserving setup").into_response();
    }
    let desired_release_id = starting_release.as_ref().map(|release| release.id.clone());

    // Generated secret inputs get their value now, once, and keep it in the
    // stored input values for every later update.
    let requested_input_values = req.input_values.clone();
    let mut input_values = existing_reservation
        .as_ref()
        .map(|record| record.input_values.clone())
        .unwrap_or_else(|| req.input_values.clone());
    if existing_reservation.is_none() {
        if let Some(stack) = starting_release
            .as_ref()
            .and_then(|release| release.stacks.get(&req.platform))
        {
            let mut validation_values = dg.setup.input_values.clone();
            validation_values.extend(input_values.clone());
            let mut inputs = stack.inputs.clone();
            if awaits_registration {
                // The installer supplies missing answers when it registers the setup.
                for input in &mut inputs {
                    input.required = false;
                }
            }
            if let Err(error) = alien_core::validate_stack_import_input_values(
                &inputs,
                &validation_values,
                req.platform,
            ) {
                return error.into_response();
            }
            crate::generated_inputs::generate_missing_input_values(
                &stack.inputs,
                req.platform,
                &mut input_values,
            );
        }
    }

    // Create the deployment first (token is set after).
    let (raw_token, _, _) = ids::generate_token(TokenType::Deployment.prefix());
    let stack_state = match req.resource_prefix.clone() {
        Some(resource_prefix) => {
            if !is_valid_resource_prefix(&resource_prefix) {
                return ErrorData::bad_request(RESOURCE_PREFIX_ERROR_MESSAGE).into_response();
            }
            Some(StackState::with_resource_prefix(
                req.platform.clone(),
                resource_prefix,
            ))
        }
        None => None,
    };

    let stack_settings = match stack_settings_for_platform(
        req.platform,
        req.stack_settings.clone(),
        state.deployment_store.enforces_endpoint_source_ranges(),
    ) {
        Ok(settings) => settings,
        Err(e) => return e.into_response(),
    };

    let setup_target = req.platform.as_str().to_string();
    let mut deployment = if let Some(existing) = existing_reservation {
        let same = existing.status == "pending"
            && existing.current_release_id.is_none()
            && existing.import_source == import_source
            && existing.platform == req.platform
            && existing.base_platform == req.base_platform
            && existing.stack_settings.as_ref() == Some(&stack_settings)
            && existing.user_environment_variables == req.environment_variables
            && existing.setup_target.as_deref() == Some(setup_target.as_str())
            && reserved_release_id.as_deref() == desired_release_id.as_deref()
            && requested_input_values
                .iter()
                .all(|(key, value)| existing.input_values.get(key) == Some(value))
            && req.resource_prefix.as_deref().is_none_or(|prefix| {
                existing
                    .stack_state
                    .as_ref()
                    .is_some_and(|state| state.resource_prefix == prefix)
            });
        if !same {
            return alien_error::AlienError::new(ErrorData::DeploymentNameConflict {
                name: req.name.clone(),
                deployment_group_id: deployment_group_id.clone(),
            })
            .into_response();
        }
        if !state.authz.can_update_deployment(&subject, &existing) {
            return ErrorData::forbidden("Cannot access this setup reservation").into_response();
        }
        existing
    } else {
        let params = CreateDeploymentParams {
            deployment_protocol_version: alien_core::deployment_protocol_version_for_platform(
                req.platform,
                req.base_platform,
            ),
            name: req.name.clone(),
            deployment_group_id: deployment_group_id.clone(),
            platform: req.platform,
            base_platform: req.base_platform,
            stack_settings,
            stack_state,
            environment_variables: req.environment_variables.clone(),
            public_subdomain: None,
            input_values,
            setup_item: None,
            deployment_token: Some(raw_token.clone()),
        };
        let result = if let Some(import_source) = import_source {
            state
                .deployment_store
                .create_setup_reservation(
                    &subject,
                    params,
                    crate::traits::SetupReservation {
                        release_id: desired_release_id
                            .clone()
                            .expect("reservation requires a release"),
                        import_source,
                        setup_target,
                        setup_fingerprint_version: 1,
                    },
                )
                .await
        } else {
            state
                .deployment_store
                .create_deployment(&subject, params)
                .await
        };
        match result {
            Ok(record) => record,
            Err(error) => return error.into_response(),
        }
    };

    // A proxy store may return its upstream's canonical token. Persist and return
    // that token, rather than a proposed secret the upstream never accepted.
    let token = deployment.deployment_token.clone();
    if let Some(raw_token) = &token {
        let key_hash = ids::sha256_hash(raw_token);
        let stored = match state.token_store.validate_token(&key_hash).await {
            Ok(value) => value,
            Err(error) => return error.into_response(),
        };
        if stored.is_none() {
            if let Err(error) = state
                .token_store
                .create_token(CreateTokenParams {
                    token_type: TokenType::Deployment,
                    key_prefix: raw_token.chars().take(12).collect(),
                    key_hash,
                    deployment_group_id: Some(deployment_group_id.clone()),
                    deployment_id: Some(deployment.id.clone()),
                })
                .await
            {
                return error.into_response();
            }
        }
    }

    // A pin given at creation holds the deployment on that release, as
    // `PUT /v1/deployments/{id}/pin` does; without one the channel's later
    // releases would replace it.
    if let (Some(pinned), Some(channels)) =
        (req.pinned_release_id.as_deref(), &state.release_channels)
    {
        let routing = DeploymentRouting {
            channel: DEFAULT_CHANNEL.to_string(),
            pinned_release_id: Some(pinned.to_string()),
        };
        if let Err(e) = channels
            .set_deployment_routing(&deployment.id, &routing)
            .await
        {
            return e.into_response();
        }
    }

    // Set the desired release if we found one
    if !awaits_registration {
        if let Some(ref release_id) = desired_release_id {
            if let Err(e) = state
                .deployment_store
                .set_deployment_desired_release(&subject, &deployment.id, release_id)
                .await
            {
                return e.into_response();
            }
            deployment.desired_release_id = desired_release_id;
        }
    }

    (
        StatusCode::CREATED,
        Json(CreateDeploymentResponse {
            deployment_model: deployment_model_for_record(&deployment),
            deployment: with_operator_signal(
                record_to_response(&deployment, None),
                state.charts.as_deref(),
            ),
            token,
        }),
    )
        .into_response()
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get,
    path = "/v1/deployments",
    tag = "deployments",
    params(
        ("deploymentGroupId" = Option<String>, Query, description = "Filter by deployment group ID"),
        ("name" = Option<String>, Query, description = "Filter by exact deployment name. Requires deploymentGroupId unless the token is scoped to a deployment group."),
        ("include" = Option<Vec<String>>, Query, description = "Include related resources (e.g. deploymentGroup)"),
    ),
    responses(
        (status = 200, description = "List of deployments", body = ListDeploymentsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
    )
))]
async fn list_deployments(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: ListDeploymentsQuery,
) -> Response {
    let subject = match auth::require_auth(&state, &headers).await {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };

    // Determine filter based on the subject's scope.
    let deployment_group_id = match &subject.scope {
        crate::auth::Scope::DeploymentGroup {
            deployment_group_id,
            ..
        } => Some(deployment_group_id.clone()),
        crate::auth::Scope::Workspace | crate::auth::Scope::Project { .. } => {
            match query.deployment_group_id.as_deref() {
                // Clients may pass a group name where an ID is expected, as the
                // hosted API accepts; resolve it the same way.
                Some(group) if !group.starts_with("dg_") => {
                    match state
                        .deployment_store
                        .list_deployment_groups(&subject)
                        .await
                    {
                        Ok(groups) => Some(
                            groups
                                .into_iter()
                                .find(|dg| {
                                    dg.name == group
                                        && state.authz.can_read_deployment_group(&subject, dg)
                                })
                                .map(|dg| dg.id)
                                .unwrap_or_else(|| group.to_string()),
                        ),
                        Err(e) => return e.into_response(),
                    }
                }
                other => other.map(str::to_string),
            }
        }
        crate::auth::Scope::Deployment { .. } => {
            return ErrorData::forbidden("Deployment tokens cannot list deployments")
                .into_response();
        }
        crate::auth::Scope::Commands { .. } => {
            return ErrorData::forbidden("Command credentials cannot list deployments")
                .into_response();
        }
        crate::auth::Scope::RemoteBindings { .. } => {
            return ErrorData::forbidden("Remote bindings credentials cannot list deployments")
                .into_response();
        }
        crate::auth::Scope::Telemetry { .. } => {
            return ErrorData::forbidden("Telemetry credentials cannot list deployments")
                .into_response();
        }
    };

    // The filter takes a group id or, as the platform's does, a group name: `<group>/<name>`
    // deployment specs pass whatever the user typed, and `alien dev` names its group
    // `local-dev` under a generated id.
    let deployment_group_id = match deployment_group_id {
        Some(id_or_name) => match resolve_deployment_group_id(&state, &subject, id_or_name).await {
            Ok(id) => Some(id),
            Err(e) => return e.into_response(),
        },
        None => None,
    };

    if query.name.is_some() && deployment_group_id.is_none() {
        return ErrorData::bad_request(
            "name filter requires deploymentGroupId unless the token is scoped to a deployment group",
        )
        .into_response();
    }

    let filter = DeploymentFilter {
        deployment_group_id,
        name: query.name.clone(),
        ..Default::default()
    };

    // The store narrows by scope; authz decides per item, as for deployment
    // groups, so capability tokens see nothing.
    let deployments: Vec<_> = match state
        .deployment_store
        .list_deployments(&subject, &filter)
        .await
    {
        Ok(d) => d
            .into_iter()
            .filter(|deployment| state.authz.can_read_deployment(&subject, deployment))
            .collect(),
        Err(e) => return e.into_response(),
    };

    let include_dg = query.include.iter().any(|i| i == "deploymentGroup");

    let mut dg_cache: std::collections::HashMap<String, Option<DeploymentGroupMinimal>> =
        std::collections::HashMap::new();

    let mut items = Vec::with_capacity(deployments.len());
    // A store need not filter by caller (SQLite does not), so `Authz` decides per item.
    for d in deployments
        .iter()
        .filter(|d| state.authz.can_read_deployment(&subject, d))
    {
        let dg_minimal = if include_dg {
            if let Some(cached) = dg_cache.get(&d.deployment_group_id) {
                cached.clone()
            } else {
                let minimal = match state
                    .deployment_store
                    .get_deployment_group(&subject, &d.deployment_group_id)
                    .await
                {
                    Ok(Some(dg)) => Some(DeploymentGroupMinimal {
                        id: dg.id,
                        name: dg.name,
                    }),
                    _ => None,
                };
                dg_cache.insert(d.deployment_group_id.clone(), minimal.clone());
                minimal
            }
        } else {
            None
        };
        items.push(with_operator_signal(
            record_to_response(d, dg_minimal),
            state.charts.as_deref(),
        ));
    }

    Json(ListDeploymentsResponse {
        items,
        next_cursor: None,
    })
    .into_response()
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get,
    path = "/v1/deployments/{id}",
    tag = "deployments",
    params(
        ("id" = String, Path, description = "Deployment ID"),
    ),
    responses(
        (status = 200, description = "Deployment details", body = DeploymentResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found"),
    )
))]
async fn get_deployment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let subject = match auth::require_auth(&state, &headers).await {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };

    let deployment = match state.deployment_store.get_deployment(&subject, &id).await {
        Ok(Some(d)) => d,
        Ok(None) => return ErrorData::not_found_deployment(&id).into_response(),
        Err(e) => return e.into_response(),
    };
    if !state.authz.can_read_deployment(&subject, &deployment) {
        return ErrorData::forbidden("Access denied").into_response();
    }

    Json(deployment_response_for_client(
        with_operator_signal(
            record_to_response(&deployment, None),
            state.charts.as_deref(),
        ),
        &headers,
    ))
    .into_response()
}

fn deployment_response_for_client(
    mut response: DeploymentResponse,
    headers: &HeaderMap,
) -> DeploymentResponse {
    // Released CLIs used a closed KeyOutputs type and an unversioned user agent.
    // Adapt only the serialized response; reconciliation still needs availability.
    if headers
        .get("user-agent")
        .and_then(|value| value.to_str().ok())
        != Some("alien-cli")
    {
        return response;
    }
    if let Some(stack) = response.stack_state.as_mut() {
        remove_legacy_key_observations(stack);
    }
    response
}

pub(super) fn remove_legacy_key_observations(stack: &mut serde_json::Value) {
    if let Some(resources) = stack
        .get_mut("resources")
        .and_then(serde_json::Value::as_object_mut)
    {
        for resource in resources.values_mut() {
            if let Some(outputs) = resource
                .get_mut("outputs")
                .and_then(serde_json::Value::as_object_mut)
            {
                if outputs.get("type").and_then(serde_json::Value::as_str) == Some("key") {
                    outputs.remove("available");
                }
            }
        }
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get,
    path = "/v1/deployments/{id}/info",
    tag = "deployments",
    params(
        ("id" = String, Path, description = "Deployment ID"),
    ),
    responses(
        (status = 200, description = "Deployment info", body = DeploymentInfoResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found"),
    )
))]
async fn get_deployment_info(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let subject = match auth::require_auth(&state, &headers).await {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };

    let deployment = match state.deployment_store.get_deployment(&subject, &id).await {
        Ok(Some(d)) => d,
        Ok(None) => return ErrorData::not_found_deployment(&id).into_response(),
        Err(e) => return e.into_response(),
    };
    if !state.authz.can_read_deployment(&subject, &deployment) {
        return ErrorData::forbidden("Access denied").into_response();
    }

    // Extract resources from stack_state
    let mut resources = std::collections::HashMap::new();
    if let Some(stack_state) = &deployment.stack_state {
        for (resource_id, resource_state) in &stack_state.resources {
            let public_endpoints = match resource_state.resource_type.as_str() {
                "worker" => stack_state
                    .get_resource_outputs::<WorkerOutputs>(resource_id)
                    .ok()
                    .map(|output| output.public_endpoints.clone()),
                "container" => stack_state
                    .get_resource_outputs::<ContainerOutputs>(resource_id)
                    .ok()
                    .map(|output| output.public_endpoints.clone()),
                "daemon" => stack_state
                    .get_resource_outputs::<DaemonOutputs>(resource_id)
                    .ok()
                    .map(|output| output.public_endpoints.clone()),
                _ => None,
            }
            .unwrap_or_default();
            let public_url = representative_public_url(&public_endpoints);
            resources.insert(
                resource_id.clone(),
                ResourceEntry {
                    resource_type: resource_state.resource_type.clone(),
                    public_url,
                    public_endpoints,
                },
            );
        }
    }

    Json(DeploymentInfoResponse {
        commands: CommandsInfo {
            url: state.config.base_url(),
            deployment_id: deployment.id.clone(),
        },
        resources,
        status: deployment.status,
        platform: deployment.platform,
        error: deployment.error,
    })
    .into_response()
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/deployments/{id}/delete",
    tag = "deployments",
    params(
        ("id" = String, Path, description = "Deployment ID"),
    ),
    request_body = DeleteDeploymentRequest,
    responses(
        (status = 202, description = "Deployment deletion accepted", body = DeleteDeploymentResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found"),
        (status = 409, description = "Setup cleanup lease is active; retry deletion after cleanup finishes or the lease expires"),
    )
))]
async fn delete_deployment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<DeleteDeploymentRequest>,
) -> Response {
    let subject = match auth::require_auth(&state, &headers).await {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };

    let deployment = match state.deployment_store.get_deployment(&subject, &id).await {
        Ok(Some(d)) => d,
        Ok(None) => return ErrorData::not_found_deployment(&id).into_response(),
        Err(e) => return e.into_response(),
    };
    if !state.authz.can_delete_deployment(&subject, &deployment) {
        return ErrorData::forbidden("Cannot delete deployment").into_response();
    }

    let response = match &req.action {
        DeleteDeploymentAction::Cleanup => {
            return ErrorData::bad_request(
                "Update your client and choose retain or erase explicitly",
            )
            .into_response();
        }
        DeleteDeploymentAction::Retain | DeleteDeploymentAction::Erase => {
            let policy = if req.action == DeleteDeploymentAction::Erase {
                alien_core::DeletionPolicy::Erase
            } else {
                alien_core::DeletionPolicy::Retain
            };
            if let Err(e) = state
                .deployment_store
                .set_delete_pending_with_policy(&subject, &id, policy)
                .await
            {
                return e.into_response();
            }
            let current = match state.deployment_store.get_deployment(&subject, &id).await {
                Ok(deployment) => deployment,
                Err(error) => return error.into_response(),
            };
            cleanup_delete_response(
                req.action,
                current
                    .as_ref()
                    .map(|d| d.status.as_str())
                    .unwrap_or("deleted"),
                current.is_some(),
            )
        }
        DeleteDeploymentAction::Detach | DeleteDeploymentAction::Forget => {
            if let Err(e) = state
                .deployment_store
                .delete_deployment(&subject, &id)
                .await
            {
                return e.into_response();
            }
            DeleteDeploymentResponse {
                action: req.action,
                cleanup_required: Some(false),
                message: "Deployment deletion accepted".to_string(),
            }
        }
    };

    (StatusCode::ACCEPTED, Json(response)).into_response()
}

/// Save settings only; retrying a failed deployment remains an explicit operation.
#[cfg_attr(feature = "openapi", utoipa::path(
    patch,
    path = "/v1/deployments/{id}/quota-warning-overrides",
    tag = "deployments",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "Deployment ID")),
    request_body = SetQuotaWarningOverridesRequest,
    responses(
        (status = 204, description = "Overrides saved without scheduling execution"),
        (status = 400, description = "Invalid quota identity or unsupported store"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found"),
        (status = 409, description = "Deployment is active or locked"),
    )
))]
async fn set_quota_warning_overrides(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SetQuotaWarningOverridesRequest>,
) -> Response {
    let subject = match auth::require_auth(&state, &headers).await {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let deployment = match state.deployment_store.get_deployment(&subject, &id).await {
        Ok(Some(d)) => d,
        Ok(None) => return ErrorData::not_found_deployment(&id).into_response(),
        Err(e) => return e.into_response(),
    };
    if !state.authz.can_update_deployment(&subject, &deployment) {
        return ErrorData::forbidden("Cannot update quota warning overrides").into_response();
    }
    if let Err(e) = alien_preflights::quotas::validate_warning_overrides(
        deployment.platform,
        &req.quota_warning_overrides,
    ) {
        return e.into_response();
    }
    // The store makes the eligibility check and JSON patch in one write. Do not
    // check status here and then overwrite settings after a manager claims work.
    match state
        .deployment_store
        .set_quota_warning_overrides(&subject, &id, &req.quota_warning_overrides)
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => {
            alien_error::AlienError::new(ErrorData::QuotaOverridesNotSaved { deployment_id: id })
                .into_response()
        }
        Err(e) => e.into_response(),
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/deployments/{id}/retry",
    tag = "deployments",
    params(
        ("id" = String, Path, description = "Deployment ID"),
    ),
    responses(
        (status = 200, description = "Retry requested"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found"),
    )
))]
async fn retry_deployment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let subject = match auth::require_auth(&state, &headers).await {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };

    let deployment = match state.deployment_store.get_deployment(&subject, &id).await {
        Ok(Some(d)) => d,
        Ok(None) => return ErrorData::not_found_deployment(&id).into_response(),
        Err(e) => return e.into_response(),
    };
    if !state.authz.can_update_deployment(&subject, &deployment) {
        return ErrorData::forbidden("Cannot retry deployment").into_response();
    }

    if !state.deployment_store.decides_retry_acceptance() && !retry_accepted(&deployment) {
        return ErrorData::bad_request(format!(
            "Deployment '{}' is in status '{}' and cannot be retried",
            deployment.id, deployment.status
        ))
        .into_response();
    }

    if let Err(e) = state
        .deployment_store
        .set_retry_requested(&subject, &id)
        .await
    {
        return e.into_response();
    }

    Json(serde_json::json!({ "success": true })).into_response()
}

/// Whether a retry may reach the deployment store.
///
/// Failed statuses retry their last operation. A deployment can also sit in
/// `provisioning` with an installed release and no desired release: a setup
/// run handed it back with no update to apply. A manager that runs only
/// pending updates never takes that deployment, so a retry must reach the
/// store, which repeats the installed release. `update-pending` retries also
/// reach the store, which decides whether pending work can safely recover.
fn retry_accepted(deployment: &DeploymentRecord) -> bool {
    const RETRYABLE_FAILED_STATUSES: [&str; 6] = [
        "preflights-failed",
        "initial-setup-failed",
        "provisioning-failed",
        "refresh-failed",
        "update-failed",
        "delete-failed",
    ];
    let handed_off_without_update = deployment.status == "provisioning"
        && deployment.current_release_id.is_some()
        && deployment.desired_release_id.is_none();
    RETRYABLE_FAILED_STATUSES.contains(&deployment.status.as_str())
        || handed_off_without_update
        || deployment.status == "update-pending"
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post,
    path = "/v1/deployments/{id}/redeploy",
    tag = "deployments",
    params(
        ("id" = String, Path, description = "Deployment ID"),
    ),
    responses(
        (status = 200, description = "Redeploy requested"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found"),
    )
))]
async fn redeploy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let subject = match auth::require_auth(&state, &headers).await {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };

    let deployment = match state.deployment_store.get_deployment(&subject, &id).await {
        Ok(Some(d)) => d,
        Ok(None) => return ErrorData::not_found_deployment(&id).into_response(),
        Err(e) => return e.into_response(),
    };
    if !state.authz.can_update_deployment(&subject, &deployment) {
        return ErrorData::forbidden("Cannot redeploy").into_response();
    }

    if let Err(e) = state.deployment_store.set_redeploy(&subject, &id).await {
        return e.into_response();
    }

    Json(serde_json::json!({ "success": true })).into_response()
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc};

    use alien_bindings::providers::{kv::local::LocalKv, storage::local::LocalStorage};
    use alien_commands::{
        dispatchers::NullCommandDispatcher,
        server::{CommandDispatcher, CommandRegistry, CommandServer},
        InMemoryCommandRegistry,
    };
    use alien_error::AlienError;
    use async_trait::async_trait;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use chrono::Utc;
    use mockall::Sequence;
    use tower::ServiceExt;

    use super::*;
    use crate::{
        auth::Subject,
        config::ManagerConfig,
        providers::{local_credentials::LocalCredentialResolver, NullTelemetryBackend, OssAuthz},
        routes::registry_proxy::{CredentialCache, PullValidationCache, RegistryRoutingTable},
        traits::{
            deployment_store::MockDeploymentStore, CreateReleaseParams, CreateTokenParams,
            ReleaseRecord, ReleaseStore, TokenRecord, TokenStore,
        },
    };

    struct UnusedReleaseStore;

    #[async_trait]
    impl ReleaseStore for UnusedReleaseStore {
        async fn create_release(
            &self,
            _caller: &Subject,
            _params: CreateReleaseParams,
        ) -> Result<ReleaseRecord, AlienError> {
            unreachable!("deployment deletion must not create a release")
        }

        async fn get_release(
            &self,
            _caller: &Subject,
            _id: &str,
        ) -> Result<Option<ReleaseRecord>, AlienError> {
            unreachable!("deployment deletion must not read a release")
        }

        async fn get_latest_release(
            &self,
            _caller: &Subject,
        ) -> Result<Option<ReleaseRecord>, AlienError> {
            unreachable!("deployment deletion must not read a release")
        }

        async fn list_releases(&self, _caller: &Subject) -> Result<Vec<ReleaseRecord>, AlienError> {
            unreachable!("deployment deletion must not list releases")
        }
    }

    struct UnusedTokenStore;

    #[async_trait]
    impl TokenStore for UnusedTokenStore {
        async fn create_token(
            &self,
            _params: CreateTokenParams,
        ) -> Result<TokenRecord, AlienError> {
            unreachable!("deployment deletion must not create a token")
        }

        async fn validate_token(&self, _key_hash: &str) -> Result<Option<TokenRecord>, AlienError> {
            unreachable!("permissive test authentication must not validate a token")
        }

        async fn delete_token(&self, _id: &str) -> Result<(), AlienError> {
            unreachable!("deployment deletion must not delete a token")
        }

        async fn list_tokens(&self) -> Result<Vec<TokenRecord>, AlienError> {
            unreachable!("deployment deletion must not list tokens")
        }

        async fn create_commands_key(
            &self,
            _deployment_id: &str,
            _key_prefix: &str,
            _key_hash: &str,
            _generation: u64,
        ) -> Result<Option<TokenRecord>, AlienError> {
            unreachable!("deployment deletion must not create a commands key")
        }

        async fn commands_key_generation(&self, _deployment_id: &str) -> Result<u64, AlienError> {
            unreachable!("deployment deletion must not read a commands key generation")
        }

        async fn revoke_commands_keys(&self, _deployment_id: &str) -> Result<(), AlienError> {
            unreachable!("deployment deletion must not revoke commands keys")
        }
    }

    fn deployment_record() -> DeploymentRecord {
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

    #[test]
    fn a_deployment_reports_its_operator_and_whether_it_is_behind_the_charts() {
        let charts = super::super::charts::ChartSettings::new(
            Some("ghcr.io/alienplatform/alien-operator:v3.3.59".to_string()),
            false,
        );
        let mut deployment = deployment_record();
        // No Operator has reported yet.
        let response = with_operator_signal(record_to_response(&deployment, None), Some(&charts));
        assert_eq!(response.operator_version, None);
        assert_eq!(response.operator_behind_target, None);

        deployment.runtime_metadata = Some(alien_core::RuntimeMetadata {
            operator_version: Some("3.3.40".to_string()),
            ..Default::default()
        });
        let behind = with_operator_signal(record_to_response(&deployment, None), Some(&charts));
        assert_eq!(behind.operator_version.as_deref(), Some("3.3.40"));
        assert_eq!(behind.operator_behind_target, Some(true));
        let json = serde_json::to_value(&behind).unwrap();
        assert_eq!(json["operatorBehindTarget"], true);

        // A manager that serves no charts has no target to compare with.
        let no_charts = with_operator_signal(record_to_response(&deployment, None), None);
        assert_eq!(no_charts.operator_behind_target, None);

        deployment.runtime_metadata = Some(alien_core::RuntimeMetadata {
            operator_version: Some("3.3.59".to_string()),
            ..Default::default()
        });
        let current = with_operator_signal(record_to_response(&deployment, None), Some(&charts));
        assert_eq!(current.operator_behind_target, Some(false));
    }

    #[test]
    fn local_retry_remains_visible_between_acquire_and_reconcile() {
        let mut deployment = deployment_record();
        deployment.platform = Platform::Local;
        deployment.status = "provisioning-failed".to_string();
        assert!(!record_to_response(&deployment, None).retry_requested);
        deployment.retry_requested = true;
        assert!(record_to_response(&deployment, None).retry_requested);
        // Acquiring clears the queue bit while keeping the failed checkpoint visible.
        deployment.retry_requested = false;
        deployment.locked_by = Some("local-manager".to_string());
        assert!(record_to_response(&deployment, None).retry_requested);
        deployment.status = "provisioning".to_string();
        assert!(!record_to_response(&deployment, None).retry_requested);
        deployment.status = "provisioning-failed".to_string();
        deployment.locked_by = None;
        assert!(
            !record_to_response(&deployment, None).retry_requested,
            "a newly committed failure is terminal"
        );
        // A heartbeat locks a refresh-failed deployment without a retry request.
        deployment.status = "refresh-failed".to_string();
        deployment.locked_by = Some("local-manager".to_string());
        assert!(!record_to_response(&deployment, None).retry_requested);
        deployment.platform = Platform::Aws;
        deployment.status = "provisioning-failed".to_string();
        deployment.locked_by = Some("cloud-manager".to_string());
        assert!(!record_to_response(&deployment, None).retry_requested);
    }

    #[tokio::test]
    async fn deployment_read_keeps_legacy_cli_outputs_without_changing_stored_key_availability() {
        let stack: StackState = serde_json::from_value(serde_json::json!({
            "platform": "aws",
            "resourcePrefix": "example",
            "resources": {
                "key": {
                    "type": "key", "status": "running",
                    "config": { "type": "key", "id": "key" },
                    "outputs": {
                        "type": "key", "available": false,
                        "fingerprint": { "provider": "aws", "key_arn": "example-key" },
                        "wrappingKeyId": "example-key"
                    }
                }
            }
        }))
        .expect("stack");
        for user_agent in ["alien-cli", "alien-cli/3.3.33", "alien-manager"] {
            let mut deployment = deployment_record();
            deployment.stack_state = Some(stack.clone());
            let mut store = MockDeploymentStore::new();
            store
                .expect_get_deployment()
                .withf(|_, id| id == "deployment-1")
                .times(1)
                .return_once(move |_, _| Ok(Some(deployment)));
            let request = Request::builder()
                .uri("/v1/deployments/deployment-1")
                .header(http::header::AUTHORIZATION, "Bearer test-token")
                .header(http::header::USER_AGENT, user_agent)
                .body(Body::empty())
                .expect("request");
            let (status, body) = send(store, request).await;
            assert_eq!(status, StatusCode::OK);
            let outputs = &body["stackState"]["resources"]["key"]["outputs"];
            assert_eq!(outputs["wrappingKeyId"], "example-key");
            assert_eq!(
                outputs.get("available"),
                if user_agent == "alien-cli" {
                    None
                } else {
                    Some(&serde_json::Value::Bool(false))
                }
            );
            // Resume from exactly the response this client read, then save a failed step.
            let mut stored = deployment_record();
            stored.stack_state = Some(stack.clone());
            let returned = stored.clone();
            let mut store = MockDeploymentStore::new();
            store
                .expect_get_deployment()
                .times(1)
                .return_once(move |_, _| Ok(Some(stored)));
            store
                .expect_reconcile()
                .times(1)
                .withf(|_, data| {
                    let key = data.state.stack_state.as_ref().unwrap().resources["key"]
                        .outputs
                        .as_ref()
                        .unwrap()
                        .downcast_ref::<alien_core::KeyOutputs>()
                        .unwrap();
                    key.available == Some(false)
                })
                .return_once(move |_, _| {
                    Ok(crate::traits::deployment_store::ReconcileOutcome {
                        record: returned,
                        target_operations_bundle_set: None,
                        target_dynamic_containers: None,
                        target_operator_image: None,
                    })
                });
            let request = Request::builder()
                .method("POST")
                .uri("/v1/sync/reconcile")
                .header(http::header::AUTHORIZATION, "Bearer test-token")
                .header(http::header::USER_AGENT, user_agent)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "deploymentId": "deployment-1", "session": "test-session",
                        "state": { "status": "preflights-failed", "platform": "aws", "protocolVersion": 1,
                            "stackState": body["stackState"] }
                    })
                    .to_string(),
                ))
                .expect("save request");
            let (status, saved) = send(store, request).await;
            assert_eq!(status, StatusCode::OK, "{saved}");
            assert_eq!(
                saved["current"]["stackState"]["resources"]["key"]["outputs"].get("available"),
                if user_agent == "alien-cli" {
                    None
                } else {
                    Some(&serde_json::Value::Bool(false))
                }
            );
            assert!(!stack.resources["key"]
                .outputs
                .as_ref()
                .expect("stored outputs")
                .as_resource_outputs()
                .is_available());
        }
    }

    #[test]
    fn legacy_teardown_response_requires_retention_upgrade() {
        let mut record = deployment_record();
        record.status = "teardown-required".to_string();
        record.runtime_metadata = None;
        assert_eq!(
            record_to_response(&record, None).status,
            "retention-required"
        );
        record.runtime_metadata = Some(alien_core::RuntimeMetadata {
            deletion_policy: alien_core::DeletionPolicy::Erase,
            ..Default::default()
        });
        assert_eq!(
            record_to_response(&record, None).status,
            "teardown-required"
        );
    }

    #[tokio::test]
    async fn legacy_cleanup_cannot_schedule_deletion() {
        let mut store = MockDeploymentStore::new();
        store
            .expect_get_deployment()
            .times(1)
            .return_once(|_, _| Ok(Some(deployment_record())));
        // No delete expectation: reaching any mutation fails the test.
        let request = Request::builder()
            .method("POST")
            .uri("/v1/deployments/deployment-1/delete")
            .header(http::header::AUTHORIZATION, "Bearer test-token")
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"action":"cleanup"}"#))
            .unwrap();
        let (status, body) = send(store, request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.to_string().contains("choose retain or erase"));
    }

    async fn cleanup_route_response(deployment_remains: bool) -> (StatusCode, serde_json::Value) {
        let deployment = deployment_record();
        let mut deployment_store = MockDeploymentStore::new();
        let mut sequence = Sequence::new();

        let initial = deployment.clone();
        deployment_store
            .expect_get_deployment()
            .times(1)
            .in_sequence(&mut sequence)
            .return_once(move |_, _| Ok(Some(initial)));
        deployment_store
            .expect_set_delete_pending_with_policy()
            .times(1)
            .in_sequence(&mut sequence)
            .return_once(|_, _, policy| {
                assert_eq!(policy, alien_core::DeletionPolicy::Retain);
                Ok(())
            });
        deployment_store
            .expect_get_deployment()
            .times(1)
            .in_sequence(&mut sequence)
            .return_once(move |_, _| Ok(deployment_remains.then_some(deployment)));

        let request = Request::builder()
            .method("POST")
            .uri("/v1/deployments/deployment-1/delete")
            .header(http::header::AUTHORIZATION, "Bearer test-token")
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"action":"retain"}"#))
            .expect("request should build");
        send(deployment_store, request).await
    }

    /// Serve `request` through the deployments router over `deployment_store`.
    async fn send(
        deployment_store: MockDeploymentStore,
        request: Request<Body>,
    ) -> (StatusCode, serde_json::Value) {
        send_with_transport(deployment_store, request, false).await
    }

    async fn send_with_transport(
        deployment_store: MockDeploymentStore,
        request: Request<Body>,
        real_http: bool,
    ) -> (StatusCode, serde_json::Value) {
        send_with_validator(
            deployment_store,
            Arc::new(crate::providers::permissive_auth::PermissiveAuthValidator::new()),
            request,
            real_http,
        )
        .await
    }

    async fn send_with_validator(
        deployment_store: MockDeploymentStore,
        auth_validator: Arc<dyn crate::traits::AuthValidator>,
        request: Request<Body>,
        real_http: bool,
    ) -> (StatusCode, serde_json::Value) {
        let temp = tempfile::tempdir().expect("test directory should be created");
        let kv: Arc<dyn alien_bindings::traits::Kv> = Arc::new(
            LocalKv::new(temp.path().join("kv"))
                .await
                .expect("test KV should initialize"),
        );
        let command_storage: Arc<dyn alien_bindings::traits::Storage> = Arc::new(
            LocalStorage::new(temp.path().join("storage").to_string_lossy().to_string())
                .expect("test command storage should initialize"),
        );
        let command_dispatcher: Arc<dyn CommandDispatcher> = Arc::new(NullCommandDispatcher);
        let command_registry: Arc<dyn CommandRegistry> =
            Arc::new(InMemoryCommandRegistry::default());
        let command_server = Arc::new(CommandServer::new(
            kv.clone(),
            command_storage,
            command_dispatcher,
            command_registry,
            "http://localhost:0/v1".to_string(),
            b"test-signing-key".to_vec(),
        ));

        let state = AppState {
            deployment_store: Arc::new(deployment_store),
            release_store: Arc::new(UnusedReleaseStore),
            project_store: Arc::new(crate::providers::SingleWorkspaceProjects),
            token_store: Arc::new(UnusedTokenStore),
            auth_validator,
            authz: Arc::new(OssAuthz),
            telemetry_backend: Arc::new(NullTelemetryBackend),
            credential_resolver: Arc::new(LocalCredentialResolver::new(temp.path().to_path_buf())),
            command_server,
            config: Arc::new(ManagerConfig::default()),
            bindings_provider: None,
            target_bindings_providers: HashMap::new(),
            kv,
            http_client: reqwest::Client::new(),
            credential_cache: Arc::new(CredentialCache::new()),
            pull_validation_cache: Arc::new(PullValidationCache::new()),
            registry_routing_table: Arc::new(
                RegistryRoutingTable::new(vec![])
                    .expect("empty registry routing table should initialize"),
            ),
            host_registrations: alien_infra::HostRegistrations::NONE,
            charts: None,
            runtime_identity: None,
            release_channels: None,
            signing: None,
            bundle_signing_key: None,
            bundle_sources: None,
            extension_bundles: None,
            log_buffer: std::sync::Arc::new(crate::dev::LogBuffer::new()),
            values: None,
            value_access: None,
            verify_limiter: std::sync::Arc::new(crate::values::VerifyLimiter::default()),
        };
        let app = router()
            .merge(super::super::sync::router())
            .with_state(state);
        if real_http {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("HTTP listener should bind");
            let address = listener
                .local_addr()
                .expect("listener should have an address");
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let (parts, body) = request.into_parts();
            let body = to_bytes(body, 1024 * 1024)
                .await
                .expect("request body should load");
            let response = reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("HTTP client should build")
                .request(parts.method, format!("http://{address}{}", parts.uri))
                .headers(parts.headers)
                .body(body)
                .send()
                .await
                .expect("HTTP route should respond");
            let status = response.status();
            let bytes = response
                .bytes()
                .await
                .expect("HTTP response body should load");
            let json = if status == StatusCode::NO_CONTENT {
                assert!(bytes.is_empty(), "204 response must be empty");
                serde_json::Value::Null
            } else {
                serde_json::from_slice(&bytes).expect("HTTP response should contain JSON")
            };
            server.abort();
            assert!(server.await.expect_err("server should stop").is_cancelled());
            return (status, json);
        }
        let response = app.oneshot(request).await.expect("route should respond");
        let status = response.status();
        let body = to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("response body should load");

        (
            status,
            serde_json::from_slice(&body).expect("response should contain JSON"),
        )
    }

    /// A validator that fails every request with a fixed error, the way an
    /// embedder's validator fails when its identity service answers.
    struct FailingValidator(AlienError);

    #[async_trait]
    impl crate::traits::AuthValidator for FailingValidator {
        async fn validate(
            &self,
            _headers: &http::HeaderMap,
        ) -> Result<Option<Subject>, AlienError> {
            Err(self.0.clone())
        }
    }

    async fn list_with_failing_validator(retryable: bool) -> (StatusCode, serde_json::Value) {
        let mut error = AlienError::new(alien_error::GenericError {
            message: "identity service answered 503 at http://identity.internal".to_string(),
        });
        error.retryable = retryable;
        list_with_validator_error(error).await
    }

    async fn list_with_validator_error(error: AlienError) -> (StatusCode, serde_json::Value) {
        // The store must not be reached when authentication fails.
        let deployment_store = MockDeploymentStore::new();
        let request = Request::builder()
            .method("GET")
            .uri("/v1/deployments")
            .header(http::header::AUTHORIZATION, "Bearer valid-key")
            .body(Body::empty())
            .expect("request should build");
        send_with_validator(
            deployment_store,
            Arc::new(FailingValidator(error)),
            request,
            true,
        )
        .await
    }

    fn override_request(overrides: &[&str]) -> Request<Body> {
        Request::builder()
            .method("PATCH")
            .uri("/v1/deployments/deployment-1/quota-warning-overrides")
            .header(http::header::AUTHORIZATION, "Bearer test-token")
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({
                    "quotaWarningOverrides": overrides,
                })
                .to_string(),
            ))
            .expect("override request should build")
    }

    #[tokio::test]
    async fn override_patch_saves_clears_and_preserves_atomic_refusal_over_http() {
        for (overrides, saved, expected) in [
            (vec!["L-1216C47A"], true, StatusCode::NO_CONTENT),
            (vec![], true, StatusCode::NO_CONTENT),
            (vec!["L-1216C47A"], false, StatusCode::CONFLICT),
        ] {
            let mut store = MockDeploymentStore::new();
            store
                .expect_get_deployment()
                .times(1)
                .returning(|_, _| Ok(Some(deployment_record())));
            let expected_ids: Vec<String> = overrides.iter().map(|id| id.to_string()).collect();
            store
                .expect_set_quota_warning_overrides()
                .withf(move |_, id, ids| id == "deployment-1" && ids == expected_ids)
                .times(1)
                .return_once(move |_, _, _| Ok(saved));
            // No retry or other settings mutation is permitted by the mock.
            let (status, body) =
                send_with_transport(store, override_request(&overrides), true).await;
            assert_eq!(status, expected, "{body}");
            if !saved {
                assert_eq!(body["code"], "QUOTA_OVERRIDES_NOT_SAVED");
                assert_eq!(body["retryable"], false);
            }
        }
    }

    #[tokio::test]
    async fn override_patch_rejects_invalid_ids_missing_records_and_unsupported_stores() {
        for (exists, quota, expected) in [
            (true, "L-TYPO", StatusCode::BAD_REQUEST),
            (true, "CPUS", StatusCode::BAD_REQUEST),
            (false, "L-1216C47A", StatusCode::NOT_FOUND),
            (true, "L-1216C47A", StatusCode::BAD_REQUEST),
        ] {
            let mut store = MockDeploymentStore::new();
            store
                .expect_get_deployment()
                .times(1)
                .return_once(move |_, _| Ok(exists.then(deployment_record)));
            if exists && quota == "L-1216C47A" {
                store
                    .expect_set_quota_warning_overrides()
                    .times(1)
                    .return_once(|_, _, _| {
                        Err(ErrorData::bad_request(
                            "This manager cannot update saved quota warning overrides",
                        )
                        .into_generic())
                    });
            }
            let (status, body) = send_with_transport(store, override_request(&[quota]), true).await;
            assert_eq!(status, expected, "{body}");
            if quota != "L-1216C47A" {
                assert_eq!(body["code"], "INVALID_QUOTA_OVERRIDE");
            }
        }
    }

    struct OverrideViewer;

    #[async_trait]
    impl crate::traits::AuthValidator for OverrideViewer {
        async fn validate(&self, _: &http::HeaderMap) -> Result<Option<Subject>, AlienError> {
            Ok(Some(Subject {
                kind: crate::auth::SubjectKind::ServiceAccount {
                    id: "viewer".into(),
                },
                workspace_id: "default".into(),
                scope: crate::auth::Scope::Deployment {
                    project_id: "default".into(),
                    deployment_id: "deployment-1".into(),
                },
                role: crate::auth::Role::DeploymentViewer,
                bearer_token: "test-token".into(),
            }))
        }
    }

    #[tokio::test]
    async fn override_patch_requires_update_authority_before_validation_or_writes() {
        let mut store = MockDeploymentStore::new();
        store
            .expect_get_deployment()
            .times(1)
            .returning(|_, _| Ok(Some(deployment_record())));
        let (status, body) = send_with_validator(
            store,
            Arc::new(OverrideViewer),
            override_request(&["L-TYPO"]),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "FORBIDDEN");
    }

    #[tokio::test]
    async fn create_rejects_unknown_quota_overrides_before_store_access() {
        for (platform, quota_id) in [("aws", "L-TYPO"), ("gcp", "L-1216C47A")] {
            let request = Request::builder()
                .method("POST")
                .uri("/v1/deployments")
                .header(http::header::AUTHORIZATION, "Bearer test-token")
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "name": "q5-override",
                        "platform": platform,
                        "deploymentGroupId": "group-1",
                        "stackSettings": { "quotaWarningOverrides": [quota_id] }
                    })
                    .to_string(),
                ))
                .expect("create request should build");
            // No store expectations: invalid settings must not read or create a deployment.
            let (status, body) =
                send_with_transport(MockDeploymentStore::new(), request, true).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["code"], "INVALID_QUOTA_OVERRIDE", "{body}");
            assert_eq!(body["retryable"], false, "{body}");
            assert!(body["message"]
                .as_str()
                .expect("message")
                .contains(quota_id));
        }
    }

    #[tokio::test]
    async fn credentials_that_cannot_be_verified_right_now_get_a_retryable_503() {
        let (status, body) = list_with_failing_validator(true).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["code"], "AUTHENTICATION_UNAVAILABLE", "{body}");
        assert_eq!(body["retryable"], true, "{body}");
        let message = body["message"].as_str().expect("message");
        assert!(
            !message.contains("identity.internal"),
            "the validator's internals must not reach the caller: {message}"
        );
    }

    #[tokio::test]
    async fn invalid_credentials_still_get_a_non_retryable_401() {
        let (status, body) = list_with_failing_validator(false).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["code"], "UNAUTHORIZED", "{body}");
        assert_eq!(body["retryable"], false, "{body}");
    }

    fn refusal(code: &str, message: &str, status: u16, internal: bool) -> AlienError {
        let mut error = AlienError::new(alien_error::GenericError {
            message: message.to_string(),
        });
        error.code = code.to_string();
        error.http_status_code = Some(status);
        error.internal = internal;
        error
    }

    #[tokio::test]
    async fn a_refusal_the_validator_marks_safe_to_show_keeps_its_status_and_message() {
        let message = "This client is too old. Upgrade it and try again.";
        let (status, body) =
            list_with_validator_error(refusal("CLIENT_UPGRADE_REQUIRED", message, 409, false))
                .await;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "CLIENT_UPGRADE_REQUIRED", "{body}");
        assert_eq!(body["message"], message, "{body}");
        assert_eq!(body["retryable"], false, "{body}");
    }

    #[tokio::test]
    async fn an_internal_or_non_client_refusal_still_gets_a_401() {
        for error in [
            refusal("CLIENT_UPGRADE_REQUIRED", "secret details", 409, true),
            refusal("UPSTREAM_FAILED", "upstream answered 502", 502, false),
            refusal("UNAUTHORIZED", "token rejected", 401, false),
        ] {
            let (status, body) = list_with_validator_error(error).await;

            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
            assert_eq!(body["code"], "UNAUTHORIZED", "{body}");
        }
    }

    /// `<group>/<name>` specs send the group's name: `alien dev` names its group `local-dev`
    /// under a generated id, and the list must find deployments in it.
    #[tokio::test]
    async fn list_resolves_a_deployment_group_by_name() {
        let mut deployment_store = MockDeploymentStore::new();
        deployment_store
            .expect_get_deployment_group()
            .returning(|_, _| Ok(None));
        deployment_store
            .expect_list_deployment_groups()
            .returning(|_| {
                Ok(vec![crate::traits::DeploymentGroupRecord {
                    id: "dg_generated".to_string(),
                    workspace_id: "default".to_string(),
                    project_id: "default".to_string(),
                    name: "local-dev".to_string(),
                    max_deployments: 100,
                    deployment_count: 1,
                    setup: Default::default(),
                    created_at: Utc::now(),
                }])
            });
        deployment_store
            .expect_list_deployments()
            .withf(|_, filter| {
                filter.deployment_group_id.as_deref() == Some("dg_generated")
                    && filter.name.as_deref() == Some("deployment-1")
            })
            .times(1)
            .returning(|_, _| {
                Ok(vec![DeploymentRecord {
                    deployment_group_id: "dg_generated".to_string(),
                    ..deployment_record()
                }])
            });

        let request = Request::builder()
            .method("GET")
            .uri("/v1/deployments?deploymentGroupId=local-dev&name=deployment-1")
            .header(http::header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .expect("request should build");
        let (status, json) = send(deployment_store, request).await;

        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["items"][0]["id"], "deployment-1");
        assert_eq!(json["items"][0]["deploymentGroupId"], "dg_generated");
    }

    async fn retry_route_response(
        deployment: DeploymentRecord,
        store_receives_retry: bool,
    ) -> (StatusCode, serde_json::Value) {
        retry_route_response_with_result(deployment, store_receives_retry, Ok(())).await
    }

    async fn retry_route_response_with_result(
        deployment: DeploymentRecord,
        store_receives_retry: bool,
        store_result: Result<(), AlienError>,
    ) -> (StatusCode, serde_json::Value) {
        retry_route_response_for_store(deployment, store_receives_retry, store_result, false).await
    }

    async fn retry_route_response_for_store(
        deployment: DeploymentRecord,
        store_receives_retry: bool,
        store_result: Result<(), AlienError>,
        store_decides: bool,
    ) -> (StatusCode, serde_json::Value) {
        let mut deployment_store = MockDeploymentStore::new();
        deployment_store
            .expect_decides_retry_acceptance()
            .return_const(store_decides);
        deployment_store
            .expect_get_deployment()
            .times(1)
            .return_once(move |_, _| Ok(Some(deployment)));
        deployment_store
            .expect_set_retry_requested()
            .withf(|caller, id| caller.bearer_token == "test-token" && id == "deployment-1")
            .times(usize::from(store_receives_retry))
            .return_once(move |_, _| store_result);

        let request = Request::builder()
            .method("POST")
            .uri("/v1/deployments/deployment-1/retry")
            .header(http::header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .expect("request should build");
        send_with_transport(deployment_store, request, true).await
    }

    #[tokio::test]
    async fn retry_goes_to_a_store_that_decides_even_when_the_record_is_running() {
        let deployment = DeploymentRecord {
            status: "running".to_string(),
            ..deployment_record()
        };
        let (status, json) = retry_route_response_for_store(deployment, true, Ok(()), true).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["success"], true);
    }

    #[tokio::test]
    async fn retry_returns_the_refusal_of_a_store_that_decides() {
        let deployment = DeploymentRecord {
            status: "running".to_string(),
            ..deployment_record()
        };
        let refusal = ErrorData::bad_request("Nothing is paused on this deployment").into_generic();
        let (status, json) =
            retry_route_response_for_store(deployment, true, Err(refusal), true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
        assert_eq!(json["message"], "Nothing is paused on this deployment");
        assert!(json.get("success").is_none(), "{json}");
    }

    #[tokio::test]
    async fn retry_keeps_the_local_rule_for_a_store_that_does_not_decide() {
        let deployment = DeploymentRecord {
            status: "running".to_string(),
            ..deployment_record()
        };
        let (status, _) = retry_route_response_for_store(deployment, false, Ok(()), false).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn retry_forwards_update_pending_to_the_store() {
        let deployment = DeploymentRecord {
            status: "update-pending".to_string(),
            current_release_id: Some("rel_installed".to_string()),
            desired_release_id: Some("rel_target".to_string()),
            configuration_revision: None,
            ..deployment_record()
        };
        let (status, json) = retry_route_response(deployment, true).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["success"], true);
    }

    #[tokio::test]
    async fn retry_preserves_the_store_refusal_for_update_pending() {
        let deployment = DeploymentRecord {
            status: "update-pending".to_string(),
            current_release_id: Some("rel_installed".to_string()),
            desired_release_id: Some("rel_target".to_string()),
            configuration_revision: None,
            ..deployment_record()
        };
        let refusal = ErrorData::bad_request("Pending work cannot safely recover").into_generic();
        let (status, json) = retry_route_response_with_result(deployment, true, Err(refusal)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
        assert_eq!(json["code"], "BAD_REQUEST");
        assert_eq!(json["message"], "Pending work cannot safely recover");
        assert_eq!(json["httpStatusCode"], 400);
        assert!(json.get("success").is_none(), "{json}");
    }

    #[tokio::test]
    async fn retry_keeps_failed_statuses_and_other_active_status_guards() {
        for (deployment_status, accepted) in [
            ("preflights-failed", true),
            ("initial-setup-failed", true),
            ("provisioning-failed", true),
            ("refresh-failed", true),
            ("update-failed", true),
            ("delete-failed", true),
            ("running", false),
            ("updating", false),
            ("refreshing", false),
            ("deleting", false),
        ] {
            let deployment = DeploymentRecord {
                status: deployment_status.to_string(),
                ..deployment_record()
            };
            let (status, json) = retry_route_response(deployment, accepted).await;
            assert_eq!(
                status,
                if accepted {
                    StatusCode::OK
                } else {
                    StatusCode::BAD_REQUEST
                },
                "{deployment_status}: {json}"
            );
            if accepted {
                assert_eq!(json["success"], true);
            } else {
                assert_eq!(json["code"], "BAD_REQUEST");
            }
        }
    }

    /// A setup run that handed a running deployment back at `provisioning` with
    /// nothing to apply leaves it with no driver; retry is how it recovers.
    #[tokio::test]
    async fn retry_reaches_the_store_for_a_handoff_without_an_update() {
        let stranded = DeploymentRecord {
            status: "provisioning".to_string(),
            current_release_id: Some("rel_installed".to_string()),
            desired_release_id: None,
            configuration_revision: None,
            ..deployment_record()
        };

        let (status, json) = retry_route_response(stranded, true).await;

        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["success"], true);
    }

    #[tokio::test]
    async fn retry_refuses_a_provisioning_deployment_that_has_work() {
        for (current, desired) in [
            // First installation: the manager is provisioning the desired release.
            (None, Some("rel_first")),
            // Update handoff: the manager is applying the desired release.
            (Some("rel_installed"), Some("rel_target")),
        ] {
            let provisioning = DeploymentRecord {
                status: "provisioning".to_string(),
                current_release_id: current.map(str::to_string),
                desired_release_id: desired.map(str::to_string),
                configuration_revision: None,
                ..deployment_record()
            };

            let (status, json) = retry_route_response(provisioning, false).await;

            assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
            assert!(
                json["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("cannot be retried")),
                "{json}"
            );
        }
    }

    #[tokio::test]
    async fn cleanup_route_requires_setup_teardown_while_deployment_remains() {
        let (status, json) = cleanup_route_response(true).await;

        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(json["action"], "retain");
        assert_eq!(json["cleanupRequired"], true);
        assert_eq!(json["message"], "Deployment deletion accepted");
    }

    #[tokio::test]
    async fn cleanup_route_reports_completed_deletion_when_record_is_gone() {
        let (status, json) = cleanup_route_response(false).await;

        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(json["action"], "retain");
        assert_eq!(json["cleanupRequired"], false);
        assert_eq!(json["message"], "Deployment deleted");
    }

    #[test]
    fn local_deployments_default_to_push_for_embedded_dev_loop() {
        let settings = stack_settings_for_platform(Platform::Local, None, false)
            .expect("local defaults should be valid");

        assert_eq!(settings.deployment_model, DeploymentModel::Push);
    }

    #[test]
    fn local_deployments_preserve_explicit_pull_model() {
        let mut requested = StackSettings::default();
        requested.deployment_model = DeploymentModel::Pull;

        let settings = stack_settings_for_platform(Platform::Local, Some(requested), false)
            .expect("local pull mode should be valid");

        assert_eq!(settings.deployment_model, DeploymentModel::Pull);
    }

    #[test]
    fn kubernetes_deployments_are_pull_mode() {
        let settings = stack_settings_for_platform(Platform::Kubernetes, None, false)
            .expect("kubernetes defaults should be valid");

        assert_eq!(settings.deployment_model, DeploymentModel::Pull);
    }

    #[test]
    fn carried_delivery_keeps_kubernetes_pull_execution() {
        let requested = StackSettings {
            airgapped: true,
            ..Default::default()
        };
        let settings =
            stack_settings_for_platform(Platform::Kubernetes, Some(requested.clone()), false)
                .unwrap();
        assert!(settings.airgapped);
        assert_eq!(settings.deployment_model, DeploymentModel::Pull);
        for platform in [
            Platform::Aws,
            Platform::Gcp,
            Platform::Azure,
            Platform::Local,
        ] {
            assert!(stack_settings_for_platform(platform, Some(requested.clone()), false).is_err());
        }
    }

    #[test]
    fn machines_deployments_reject_pull_model() {
        let mut requested = StackSettings::default();
        requested.deployment_model = DeploymentModel::Pull;

        let error = stack_settings_for_platform(Platform::Machines, Some(requested), false)
            .expect_err("machines deployments should reject pull mode");

        assert!(error
            .to_string()
            .contains("must use deploymentModel 'push'"));
    }
    #[test]
    fn settings_for_a_new_deployment_refuse_invalid_endpoint_source_ranges() {
        let with = |ranges: Vec<String>, access| StackSettings {
            endpoint_source_ranges: ranges,
            endpoint_access: access,
            ..StackSettings::default()
        };
        let internet = alien_core::EndpointAccess::Internet;
        let too_many: Vec<String> = (0..26).map(|i| format!("10.0.{i}.0/24")).collect();
        for (settings, named) in [
            (with(vec!["bogus".into()], internet), "bogus"),
            (with(vec!["10.0.0.1/24".into()], internet), "10.0.0.1/24"),
            (
                with(vec!["10.0.0.0/24".into(), "10.0.0.0/24".into()], internet),
                "10.0.0.0/24",
            ),
            (with(too_many, internet), "25"),
            (
                with(
                    vec!["10.0.0.0/24".into()],
                    alien_core::EndpointAccess::Private,
                ),
                "10.0.0.0/24",
            ),
        ] {
            let error = stack_settings_for_platform(Platform::Aws, Some(settings), true)
                .expect_err("invalid ranges are refused");
            assert!(error.to_string().contains(named), "{error}");
        }
        let ok = with(vec!["203.0.113.0/24".into()], internet);
        assert!(stack_settings_for_platform(Platform::Aws, Some(ok.clone()), true).is_ok());

        // A manager whose controllers do not apply the list refuses it, and still
        // accepts settings without one.
        let error = stack_settings_for_platform(Platform::Aws, Some(ok), false)
            .expect_err("a manager that cannot enforce the list refuses it");
        assert!(error.to_string().contains("does not enforce"), "{error}");
        assert!(stack_settings_for_platform(Platform::Aws, None, false).is_ok());
    }
}
