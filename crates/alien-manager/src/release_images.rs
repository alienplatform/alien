//! Whether this manager's registry holds the images of a release it is about to deploy.
//!
//! Deployments pull only from their own manager's registry. A release made before this manager
//! served the project, or whose images did not reach it, can't run here until a new release
//! pushes them.

use std::time::Duration;

use alien_bindings::traits::{ArtifactRegistryPermissions, RegistryAuthMethod};
use alien_core::{
    image_rewrite::{strip_registry_host, strip_url_scheme},
    release_statement::code_image,
    sandbox_build_role::SANDBOX_BUNDLE_STORAGE_ID,
    Resource, ResourceLifecycle, ResourceStatus, Sandbox, SandboxCode, Stack,
};
use alien_error::{AlienError, Context, IntoAlienError};
use tracing::warn;

use crate::error::{ErrorData, Result};
use crate::registry_access::image_repository_path;
use crate::routes::registry_proxy::{
    is_valid_digest, is_valid_repository_name, is_valid_tag, RegistryRoutingTable,
};
use crate::traits::DeploymentRecord;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

const MANIFEST_MEDIA_TYPES: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.docker.distribution.manifest.v2+json";

/// Fails naming the first resource of `stack` whose image belongs in the project's repositories
/// on this manager, at `host`, and is not there. Images from anywhere else are not looked up.
///
/// Answers whether every lookup was answered. One that could not be is logged and does not stop
/// the deployment, whose own pull reports a registry that stays down.
pub(crate) async fn ensure_in_registry(
    routes: &RegistryRoutingTable,
    http: &reqwest::Client,
    host: &str,
    deployment: &DeploymentRecord,
    release_id: &str,
    stack: &Stack,
) -> Result<bool> {
    // A resource the deployment turned off is never pulled. Answers that don't resolve fail the
    // deployment with an error of their own, which says what to fix.
    let gate_answers = deployment
        .runtime_metadata
        .as_ref()
        .map(|metadata| metadata.persisted_gate_answers.clone())
        .unwrap_or_default();
    let Ok(declined) = alien_core::declined_live_resources(
        stack,
        &deployment.input_values,
        &gate_answers,
        &alien_deployment::frozen_gating_inputs(stack, deployment.platform),
        deployment.platform,
    ) else {
        return Ok(false);
    };
    // A sandbox released with a published bundle pulls the image it was built from only to render
    // its own bundle, which takes the Storage that setup adds for that.
    let has_bundle_storage = deployment
        .stack_state
        .as_ref()
        .is_some_and(|state| state.resources.contains_key(SANDBOX_BUNDLE_STORAGE_ID));
    let deployed = stack
        .resources()
        .filter(|(resource_id, _)| !declined.contains(resource_id));
    let lookups = deployed.flat_map(|(resource_id, entry)| {
        let renders_bundle = has_bundle_storage && entry.lifecycle == ResourceLifecycle::Live;
        // A resource that keeps the image it runs from the same address may never pull it again,
        // so an update that only changes its settings works even if the registry lost the image.
        let running: Vec<&str> = deployment
            .stack_state
            .as_ref()
            .and_then(|state| state.resources.get(resource_id))
            .filter(|state| state.status == ResourceStatus::Running)
            .map(|state| pulled_images(&state.config, renders_bundle).collect())
            .unwrap_or_default();
        pulled_images(&entry.config, renders_bundle)
            .filter(move |image| !running.contains(image))
            .filter_map(|image| project_image(routes, host, &deployment.project_id, image))
            .map(move |(repository, reference)| async move {
                let lookup = manifest_exists(routes, http, &repository, &reference);
                let found = tokio::time::timeout(LOOKUP_TIMEOUT, lookup)
                    .await
                    .unwrap_or_else(|_| Err(lookup_failed(&repository, "it took too long")));
                (resource_id, found)
            })
    });
    let mut all_answered = true;
    for (resource_id, found) in futures::future::join_all(lookups).await {
        match found {
            Ok(true) => {}
            Ok(false) => {
                return Err(AlienError::new(ErrorData::ReleaseImageNotInRegistry {
                    release_id: release_id.to_string(),
                    resource_id: resource_id.clone(),
                }))
            }
            Err(error) => {
                all_answered = false;
                warn!(%release_id, %resource_id, %error, "Could not look up a release image");
            }
        }
    }
    Ok(all_answered)
}

/// The images deploying `resource` pulls from the registry.
fn pulled_images(resource: &Resource, renders_bundle: bool) -> impl Iterator<Item = &str> {
    let bundled_from = resource
        .downcast_ref::<Sandbox>()
        .filter(|_| renders_bundle)
        .and_then(|sandbox| match &sandbox.code {
            SandboxCode::Image { bundled_from, .. } => bundled_from.as_deref(),
            SandboxCode::Source { .. } => None,
        });
    code_image(resource).into_iter().chain(bundled_from)
}

fn lookup_failed(repository: &str, reason: &str) -> AlienError<ErrorData> {
    ErrorData::internal(format!(
        "Looking up '{repository}' in the registry failed: {reason}"
    ))
}

/// The repository and the tag or digest of `image`, if it names a repository of the project at
/// `host`.
fn project_image(
    routes: &RegistryRoutingTable,
    host: &str,
    project_id: &str,
    image: &str,
) -> Option<(String, String)> {
    if strip_url_scheme(image).split_once('/')?.0 != host {
        return None;
    }
    let repository = image_repository_path(image)?;
    // The name becomes part of a URL: an invalid one, such as one with `..`, could name another
    // repository there than the one checked here.
    if !is_valid_repository_name(&repository)
        || routes.project_id_for_repo(&repository) != Some(project_id)
    {
        return None;
    }
    let path = strip_registry_host(image)?;
    let named = path.strip_prefix(&repository)?;
    let reference = match named.split_once('@') {
        Some((_, digest)) => Some(digest).filter(|digest| is_valid_digest(digest)),
        None => named.strip_prefix(':').filter(|tag| is_valid_tag(tag)),
    }?;
    Some((repository, reference.to_string()))
}

async fn manifest_exists(
    routes: &RegistryRoutingTable,
    http: &reqwest::Client,
    repository: &str,
    reference: &str,
) -> Result<bool> {
    let route = routes
        .resolve(repository)
        .ok_or_else(|| lookup_failed(repository, "no registry serves it"))?;
    let registry = route
        .provider
        .load_artifact_registry(&route.binding_name)
        .await
        .context(ErrorData::InternalError {
            message: "Failed to load the artifact registry".to_string(),
        })?;
    let credentials = registry
        .generate_credentials(repository, ArtifactRegistryPermissions::Pull, Some(3600))
        .await
        .context(ErrorData::InternalError {
            message: "Failed to generate registry pull credentials".to_string(),
        })?;
    let url = format!(
        "{}/v2/{repository}/manifests/{reference}",
        registry.registry_endpoint().trim_end_matches('/')
    );
    let mut request = http
        .head(url)
        .header(reqwest::header::ACCEPT, MANIFEST_MEDIA_TYPES);
    request = match credentials.auth_method {
        RegistryAuthMethod::Bearer => request.bearer_auth(&credentials.password),
        RegistryAuthMethod::Basic if credentials.username.is_empty() => request,
        RegistryAuthMethod::Basic => {
            request.basic_auth(&credentials.username, Some(&credentials.password))
        }
    };
    let response = request
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::InternalError {
            message: "The registry did not answer".to_string(),
        })?;
    match response.status() {
        status if status.is_success() => Ok(true),
        reqwest::StatusCode::NOT_FOUND => Ok(false),
        status => Err(lookup_failed(
            repository,
            &format!("it answered HTTP {}", status.as_u16()),
        )),
    }
}
