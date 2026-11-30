//! `GET /v1/manager` — what this manager is and what it serves.
//!
//! Clients use it to address the manager the way deployments reach it (its
//! public URL) and to decide which features to offer, instead of guessing
//! from how they connected.

use axum::{
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::Serialize;

use super::{auth, AppState};

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ManagerInfoResponse {
    /// Public URL deployments and customers use to reach this manager.
    pub url: String,
    /// Registry host (`host[:port]`) release images and charts are pulled from.
    pub registry_host: String,
    /// Manager version.
    pub version: String,
    /// Features this manager serves.
    pub capabilities: ManagerCapabilities,
    /// Operator image the charts this manager serves install.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operator_image: Option<String>,
    /// Public key (`ed25519:<base64>`) that air-gapped environments verify
    /// bundles from this manager with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_signing_key: Option<String>,
    /// The chain of keys that sign air-gapped bundles beside
    /// `bundleSigningKey`, version 1 first. Absent when the manager signs
    /// with the Ed25519 key alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_key_chain: Option<Vec<alien_signing::SignedStatement>>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ManagerCapabilities {
    /// Always false: container tunnels were removed. Still served because
    /// CLIs released before the removal require the field.
    pub tunnels: bool,
    /// Helm charts at `oci://<registryHost>/charts/<stack>`.
    pub charts: bool,
    /// Deployment values held by this manager at `/v1/values/{scope}`. The
    /// number is the version of that API; absent when values are not served.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<u32>,
}

pub fn router() -> Router<AppState> {
    Router::new().route("/v1/manager", get(manager_info))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get,
    path = "/v1/manager",
    tag = "manager",
    responses(
        (status = 200, description = "Manager information", body = ManagerInfoResponse)
    ),
    security(
        ("bearer" = [])
    )
))]
async fn manager_info(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(e) = auth::require_auth(&state, &headers).await {
        return e.into_response();
    }
    let url = state.config.base_url();
    Json(ManagerInfoResponse {
        registry_host: alien_core::image_rewrite::strip_url_scheme(&url).to_string(),
        url: url.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        capabilities: ManagerCapabilities {
            tunnels: false,
            charts: state.charts.is_some(),
            values: (state
                .values
                .as_ref()
                .is_some_and(|store| store.accepts_writes())
                && state.value_access.is_some())
            .then_some(1),
        },
        operator_image: state
            .charts
            .as_ref()
            .map(|charts| charts.deployed_operator_image(&state.config.base_url())),
        bundle_signing_key: state
            .bundle_signing_key
            .as_ref()
            .map(|key| key.public_key()),
        bundle_key_chain: state
            .bundle_signing_key
            .as_ref()
            .and_then(|key| key.key_chain()),
    })
    .into_response()
}
