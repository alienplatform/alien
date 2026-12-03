//! The credential a controller pulls from the manager's registry with.

use alien_core::ENV_ALIEN_DEPLOYMENT_ID;
use alien_error::AlienError;

use crate::{
    core::ResourceControllerContext,
    error::{ErrorData, Result},
};

fn invalid(resource_id: &str, message: &str) -> AlienError<ErrorData> {
    AlienError::new(ErrorData::ResourceConfigInvalid {
        resource_id: Some(resource_id.to_owned()),
        message: message.to_owned(),
    })
}

pub(crate) fn deployment_id<'a>(
    ctx: &'a ResourceControllerContext<'_>,
    resource_id: &str,
) -> Result<&'a str> {
    let mut ids = ctx
        .deployment_config
        .environment_variables
        .variables
        .iter()
        .filter(|variable| variable.name == ENV_ALIEN_DEPLOYMENT_ID);
    let id = ids.next().ok_or_else(|| {
        invalid(
            resource_id,
            "Runtime authority requires a deployment identity",
        )
    })?;
    if ids.next().is_some()
        || id.target_resources.is_some()
        || id.value.is_empty()
        || id.var_type != alien_core::EnvironmentVariableType::Plain
    {
        return Err(invalid(
            resource_id,
            "Runtime deployment identity must be unique, plain and untargeted",
        ));
    }
    Ok(&id.value)
}

/// The manager's bounded pull credential for this deployment, or its deployment token where the
/// manager issues no runtime credentials.
pub(crate) async fn pull_credential(
    ctx: &ResourceControllerContext<'_>,
    resource_id: &str,
) -> Result<String> {
    if ctx.deployment_config.runtime_identity_audience.is_none() {
        let missing = "Registry pull authority is unavailable: the deployment holds no \
                       deployment token and the manager issues no runtime credentials";
        return ctx
            .deployment_config
            .deployment_token
            .clone()
            .ok_or_else(|| invalid(resource_id, missing));
    }
    let id = deployment_id(ctx, resource_id)?;
    let credential = ctx
        .service_provider
        .runtime_registry_pull_credential(id)
        .await?
        .ok_or_else(|| {
            invalid(
                resource_id,
                "Registry pull authority is unavailable: the deployment config names a runtime \
                 credential audience, but this controller has no runtime credential source",
            )
        })?;
    let now = chrono::Utc::now();
    if credential.token.is_empty()
        || credential.expires_at <= now
        || credential.expires_at
            > now
                + alien_client_core::runtime_credentials::REGISTRY_PULL_LIFETIME
                + alien_client_core::runtime_credentials::ALLOWED_CLOCK_SKEW
    {
        return Err(invalid(
            resource_id,
            "Registry pull authority is invalid: the manager returned a credential with an empty \
             token or a lifetime outside its allowed window",
        ));
    }
    Ok(credential.token)
}
