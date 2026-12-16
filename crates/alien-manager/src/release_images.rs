//! Whether this manager's registry holds the images of a release it is about to deploy.
//!
//! Deployments pull only from their own manager's registry. A release made before this manager
//! served the project, or whose images did not reach it, can't run here until a new release
//! pushes them.

use std::time::Duration;

use alien_bindings::traits::{ArtifactRegistryPermissions, RegistryAuthMethod};
use alien_core::{
    image_rewrite::strip_registry_host, release_statement::code_image, Sandbox, SandboxCode, Stack,
};
use alien_error::{AlienError, Context, IntoAlienError};
use tracing::warn;

use crate::error::{ErrorData, Result};
use crate::registry_access::image_repository_path;
use crate::routes::registry_proxy::RegistryRoutingTable;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

const MANIFEST_MEDIA_TYPES: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.docker.distribution.manifest.v2+json";

/// Fails naming the first resource of `stack` whose image belongs in the project's repositories
/// on this manager and is not there. Images from anywhere else are not looked up.
///
/// Answers whether every lookup was answered. One that could not be is logged and does not stop
/// the deployment, whose own pull reports a registry that stays down.
pub(crate) async fn ensure_in_registry(
    routes: &RegistryRoutingTable,
    http: &reqwest::Client,
    project_id: &str,
    release_id: &str,
    stack: &Stack,
) -> Result<bool> {
    let mut all_answered = true;
    for (resource_id, entry) in stack.resources() {
        let bundled_from = entry
            .config
            .downcast_ref::<Sandbox>()
            .and_then(|sandbox| match &sandbox.code {
                SandboxCode::Image { bundled_from, .. } => bundled_from.as_deref(),
                SandboxCode::Source { .. } => None,
            });
        for image in code_image(&entry.config).into_iter().chain(bundled_from) {
            let Some((repository, reference)) = project_image(routes, project_id, image) else {
                continue;
            };
            match manifest_exists(routes, http, &repository, &reference).await {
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
    }
    Ok(all_answered)
}

/// The repository and the tag or digest of `image`, if it names a repository of the project.
fn project_image(
    routes: &RegistryRoutingTable,
    project_id: &str,
    image: &str,
) -> Option<(String, String)> {
    let repository = image_repository_path(image)?;
    if routes.project_id_for_repo(&repository) != Some(project_id) {
        return None;
    }
    let path = strip_registry_host(image)?;
    let named = path.strip_prefix(&repository)?;
    let reference = match named.split_once('@') {
        Some((_, digest)) => digest,
        None => named.strip_prefix(':')?,
    };
    Some((repository.clone(), reference.to_string()))
}

async fn manifest_exists(
    routes: &RegistryRoutingTable,
    http: &reqwest::Client,
    repository: &str,
    reference: &str,
) -> Result<bool> {
    let failed = |reason: &str| {
        ErrorData::internal(format!(
            "Looking up '{repository}' in the registry failed: {reason}"
        ))
    };
    let route = routes
        .resolve(repository)
        .ok_or_else(|| failed("no registry serves it"))?;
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
        .timeout(LOOKUP_TIMEOUT)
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
        status => Err(failed(&format!("it answered HTTP {}", status.as_u16()))),
    }
}
