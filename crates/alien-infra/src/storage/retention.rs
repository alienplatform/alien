//! Protect retained storage before removing runtime access.

use alien_aws_clients::s3::{QueueConfiguration, S3Api};
use alien_azure_clients::azure::models::blob::{
    BlobContainer, ContainerProperties, ContainerPropertiesPublicAccess,
};
use alien_client_core::ErrorData as ClientError;
use alien_core::{
    AwsClientConfig, ClientConfig, ExternalBindings, InitialSetupAuthority, Platform,
    ResourceLifecycle, ResourceStatus, StackResourceState, StackState, Storage,
};
use alien_error::{AlienError, Context, ContextError, IntoAlienError};
use alien_gcp_clients::gcs::{Bucket, GcsApi, IamConfiguration, Lifecycle};
use serde_json::Value;
use tracing::warn;

use super::{AwsStorageController, AzureStorageController, GcpStorageController};
use crate::{
    core::aws_ownership::is_retained_resource_ours, infra_requirements::azure_utils,
    queue::aws::AwsQueueController, ErrorData, PlatformServiceProvider, Result,
    StackResourceStateExt,
};

/// The S3 queue configurations setup wrote for a Storage's rules, now or before its last
/// update, with queue ARNs read from the installed queue state. A rule whose queue is no
/// longer in state, or never recorded a name, can't be recognised by its rule; its entries
/// are then removed only if they carry our Id, so a retry after lost state isn't blocked.
fn setup_written_rules(
    state: &StackState,
    resource: &StackResourceState,
    config: &AwsClientConfig,
    id: &str,
) -> Result<Vec<QueueConfiguration>> {
    let mut rules = Vec::new();
    for storage in std::iter::once(&resource.config)
        .chain(resource.previous_config.iter())
        .filter_map(|config| config.downcast_ref::<Storage>())
    {
        for notification in &storage.notifications {
            let queue = match state.resources.get(&notification.queue.id) {
                Some(queue) if queue.internal_state.is_some() => {
                    queue.get_internal_controller_typed::<AwsQueueController>()?
                }
                _ => {
                    warn!(storage = %id, queue = %notification.queue.id, "Notified queue has no installed state; removing only Id-tagged notifications");
                    continue;
                }
            };
            let Some(name) = queue.queue_name.as_deref() else {
                warn!(storage = %id, queue = %notification.queue.id, "Notified queue has no recorded name; removing only Id-tagged notifications");
                continue;
            };
            rules.push(super::aws_notifications::queue_configuration(
                notification,
                format!("arn:aws:sqs:{}:{}:{name}", config.region, config.account_id),
                None,
            ));
        }
    }
    Ok(rules)
}

/// Stop S3/GCS lifecycle actions and revoke declared public reads on retained storage.
///
/// Only storage whose lifecycle is in `lifecycles` is touched: runtime cleanup passes Live,
/// and the setup authority passes both when it finishes retention, because Frozen storage is
/// setup-owned. This operation does not certify removal of workload or management access.
/// Every retry re-reads provider state; saved resource identities and recovery data stay intact.
/// Returns false while a provider is still removing owned notifications; the caller waits and
/// calls again, as it does for retained KV.
pub async fn protect_retained_storage(
    state: &StackState,
    retained_ids: &[String],
    client_config: &ClientConfig,
    provider: &dyn PlatformServiceProvider,
    external_bindings: &ExternalBindings,
    lifecycles: &[ResourceLifecycle],
    setup_authority: InitialSetupAuthority,
) -> Result<bool> {
    let mut complete = true;
    for id in retained_ids {
        let resource = state
            .resources
            .get(id)
            .ok_or_else(|| invalid(id, "Retained resource is missing from installed state"))?;
        let Some(storage) = resource
            .config
            .downcast_ref::<Storage>()
            .or_else(|| resource.previous_config.as_ref()?.downcast_ref::<Storage>())
        else {
            continue;
        };
        // During a type change the installed table, rather than the desired
        // bucket, is protected by the KV retention path.
        if resource
            .internal_state
            .as_ref()
            .and_then(|value| value.get("type"))
            .and_then(Value::as_str)
            == Some("AwsKvController")
            && std::iter::once(&resource.config)
                .chain(resource.previous_config.iter())
                .any(|config| config.downcast_ref::<alien_core::Kv>().is_some())
        {
            continue;
        }
        // A binding without a controller was adopted, not provisioned by this deployment.
        // Adding a binding later must not exempt a resource we actually created.
        if resource.internal_state.is_none()
            && external_bindings
                .get_storage(id)
                .context(cloud_error(id))?
                .is_some()
        {
            continue;
        }
        let was_public = storage.public_read
            || resource
                .previous_config
                .as_ref()
                .and_then(|previous| previous.downcast_ref::<Storage>())
                .is_some_and(|previous| previous.public_read);
        let platform = resource.controller_platform.unwrap_or(state.platform);
        let has_local_notifications = platform == Platform::Local
            && (!storage.notifications.is_empty()
                || resource
                    .previous_config
                    .as_ref()
                    .and_then(|previous| previous.downcast_ref::<Storage>())
                    .is_some_and(|previous| !previous.notifications.is_empty()));
        if (!was_public
            && !has_local_notifications
            && !matches!(platform, Platform::Aws | Platform::Gcp | Platform::Azure))
            || resource.status == ResourceStatus::Deleted
        {
            continue;
        }
        let lifecycle = match resource.lifecycle {
            Some(lifecycle) if lifecycles.contains(&lifecycle) => lifecycle,
            Some(_) => continue,
            None => {
                return Err(invalid(
                    id,
                    "Storage lifecycle is required before protecting retained data",
                ));
            }
        };
        match platform {
            Platform::Aws => {
                let controller =
                    resource.get_internal_controller_typed::<AwsStorageController>()?;
                let name = controller.bucket_name.as_deref().ok_or_else(|| {
                    invalid(
                        id,
                        "Restore the recorded bucket identity before protecting retained data",
                    )
                })?;
                let config = client_config
                    .aws_config()
                    .ok_or_else(|| invalid(id, "AWS runtime credentials are required"))?;
                let client = provider.get_aws_s3_client(config).await?;
                // Legacy checkpoints may contain a name saved before a failed create.
                let tags = match client.get_bucket_tagging(name).await {
                    Ok(tags) => Some(tags),
                    Err(error) if missing(&error) => None,
                    Err(error) => return Err(error.context(cloud_error(id))),
                };
                if tags.as_ref().is_some_and(|tags| {
                    !is_retained_resource_ours(
                        tags,
                        &state.resource_prefix,
                        id,
                        Storage::RESOURCE_TYPE.as_ref(),
                        lifecycle,
                        setup_authority,
                    )
                }) {
                    return Err(invalid(
                        id,
                        "Bucket ownership tags do not match the retained resource",
                    ));
                }
                if tags.is_none() {
                    continue;
                }
                if controller.notifications_managed
                    || !storage.notifications.is_empty()
                    || resource
                        .previous_config
                        .as_ref()
                        .and_then(|previous| previous.downcast_ref::<Storage>())
                        .is_some_and(|previous| !previous.notifications.is_empty())
                {
                    let setup_rules = if lifecycle == ResourceLifecycle::Frozen {
                        setup_written_rules(state, resource, config, id)?
                    } else {
                        Vec::new()
                    };
                    super::aws_notifications::remove_owned(
                        client.as_ref(),
                        &state.resource_prefix,
                        name,
                        id,
                        &setup_rules,
                    )
                    .await?;
                }
                stop_s3_lifecycle(client.as_ref(), name, id).await?;
                if was_public {
                    revoke_s3_public_read(client.as_ref(), name, id).await?;
                }
            }
            Platform::Gcp => {
                let controller =
                    resource.get_internal_controller_typed::<GcpStorageController>()?;
                let name = controller.bucket_name.as_deref().ok_or_else(|| {
                    invalid(
                        id,
                        "Restore the recorded bucket identity before protecting retained data",
                    )
                })?;
                let config = client_config
                    .gcp_config()
                    .ok_or_else(|| invalid(id, "GCP runtime credentials are required"))?;
                let client = provider.get_gcp_gcs_client(config)?;
                let observed = match client.get_bucket(name.to_string()).await {
                    Ok(bucket) => bucket,
                    Err(error) if missing(&error) => continue,
                    Err(error) => return Err(error.context(cloud_error(id))),
                };
                if controller.notifications_managed
                    || !storage.notifications.is_empty()
                    || resource
                        .previous_config
                        .as_ref()
                        .and_then(|previous| previous.downcast_ref::<Storage>())
                        .is_some_and(|previous| !previous.notifications.is_empty())
                {
                    super::gcp_notifications::remove_owned(client.as_ref(), name, id).await?;
                }
                if !was_public {
                    stop_gcs_lifecycle(client.as_ref(), name, id, &observed).await?;
                    continue;
                }
                if observed
                    .iam_configuration
                    .as_ref()
                    .and_then(|iam| iam.public_access_prevention.as_deref())
                    != Some("enforced")
                {
                    // Preserve UBLA and private/conditional IAM grants. PAP also blocks old
                    // public ACL grants without changing the bucket's ACL ownership model.
                    client
                        .update_bucket(
                            name.to_string(),
                            Bucket {
                                iam_configuration: Some(IamConfiguration {
                                    uniform_bucket_level_access: None,
                                    public_access_prevention: Some("enforced".to_string()),
                                }),
                                ..Default::default()
                            },
                        )
                        .await
                        .context(cloud_error(id))?;
                }
                super::gcp::update_public_viewer(client.as_ref(), name, id, false).await?;
                stop_gcs_lifecycle(client.as_ref(), name, id, &observed).await?;
            }
            Platform::Azure => {
                let controller =
                    resource.get_internal_controller_typed::<AzureStorageController>()?;
                let name = controller.container_name.as_deref().ok_or_else(|| {
                    invalid(
                        id,
                        "Restore the recorded container identity before revoking public access",
                    )
                })?;
                let account = controller.storage_account_name.as_deref().ok_or_else(|| invalid(id, "Restore the recorded storage account identity before revoking public access"))?;
                let group = azure_utils::get_resource_group_name(state)?;
                let config = client_config
                    .azure_config()
                    .ok_or_else(|| invalid(id, "Azure runtime credentials are required"))?;
                if controller.notifications_managed
                    || !storage.notifications.is_empty()
                    || resource
                        .previous_config
                        .as_ref()
                        .and_then(|previous| previous.downcast_ref::<Storage>())
                        .is_some_and(|previous| !previous.notifications.is_empty())
                {
                    let notifications = provider.get_azure_event_grid_client(config)?;
                    let source = super::azure_notifications::source_id(
                        &config.subscription_id,
                        &group,
                        account,
                    );
                    complete &= super::azure_notifications::remove_owned(
                        notifications.as_ref(),
                        &source,
                        name,
                        id,
                    )
                    .await?;
                }
                let client = provider.get_azure_blob_container_client(config)?;
                let observed = match client.get_blob_container(&group, account, name).await {
                    Ok(container) => container,
                    Err(error) if missing(&error) => continue,
                    Err(error) => return Err(error.context(cloud_error(id))),
                };
                // The account policy is setup-owned: runtime verifies safety instead of
                // rewriting shared rules with a container's permissions.
                match client.get_management_policy(&group, account).await {
                    Ok(policy) => {
                        let policy = serde_json::to_value(policy)
                            .into_alien_error()
                            .context(cloud_error(id))?;
                        verify_azure_retention_policy(&policy, name, id)?;
                    }
                    Err(error) if missing(&error) => {}
                    Err(error) => return Err(error.context(cloud_error(id))),
                }
                if !was_public {
                    continue;
                }
                if observed
                    .properties
                    .as_ref()
                    .and_then(|properties| properties.public_access.as_ref())
                    == Some(&ContainerPropertiesPublicAccess::None)
                {
                    continue;
                }
                // Patch this container only: the shared account can serve other workloads.
                client
                    .update_blob_container(
                        &group,
                        account,
                        name,
                        &BlobContainer {
                            properties: Some(ContainerProperties {
                                public_access: Some(ContainerPropertiesPublicAccess::None),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    )
                    .await
                    .context(cloud_error(id))?;
            }
            Platform::Local =>
            {
                #[cfg(feature = "local")]
                if has_local_notifications {
                    let manager = provider
                        .get_local_storage_manager()
                        .ok_or_else(|| invalid(id, "Local storage manager is unavailable"))?;
                    manager
                        .stop_notifications(id)
                        .await
                        .context(cloud_error(id))?;
                }
            }
            Platform::Test => {}
            _ => {
                return Err(invalid(
                    id,
                    "Public storage revocation requires a supported cloud retention path",
                ));
            }
        }
    }
    Ok(complete)
}

/// Require applicable Azure lifecycle deletion rules to be disabled before handoff.
fn verify_azure_retention_policy(policy: &Value, container: &str, id: &str) -> Result<()> {
    let rules = policy
        .pointer("/properties/policy/rules")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid(id, "Azure lifecycle policy has no readable rule inventory"))?;
    let prefix = format!("{container}/");
    for rule in rules {
        let filters = rule
            .pointer("/definition/filters/prefixMatch")
            .and_then(Value::as_array);
        let applies = match filters {
            Some(filters) if !filters.is_empty() => filters.iter().any(|value| {
                value
                    .as_str()
                    .is_none_or(|filter| prefix.starts_with(filter) || filter.starts_with(&prefix))
            }),
            _ => true,
        };
        if !applies {
            continue;
        }
        let actions = rule
            .pointer("/definition/actions")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                invalid(
                    id,
                    "Azure lifecycle policy has an unreadable applicable action",
                )
            })?;
        let deletes = actions.iter().any(|(kind, action)| {
            !matches!(kind.as_str(), "baseBlob" | "snapshot" | "version")
                || action.get("delete").is_some_and(|delete| !delete.is_null())
        });
        if !deletes {
            continue;
        }
        if rule.get("enabled").and_then(Value::as_bool) != Some(false) {
            return Err(AlienError::new(ErrorData::SetupRerunRequired {
                resource_id: id.to_string(),
                message: "Disable Azure lifecycle delete rules affecting this retained container using the original setup/account administrator, then retry deletion. Shared account policies are not rewritten by runtime; retention is not complete.".into(),
            }));
        }
    }
    Ok(())
}

fn missing(error: &AlienError<ClientError>) -> bool {
    matches!(
        error.error,
        Some(ClientError::RemoteResourceNotFound { .. })
    )
}

fn invalid(id: &str, message: &str) -> AlienError<ErrorData> {
    AlienError::new(ErrorData::ResourceConfigInvalid {
        resource_id: Some(id.to_string()),
        message: message.to_string(),
    })
}

fn cloud_error(id: &str) -> ErrorData {
    ErrorData::CloudPlatformError {
        resource_id: Some(id.to_string()),
        message: "Failed to protect retained storage; restore the required setup grants and retry deletion".to_string(),
    }
}

async fn stop_gcs_lifecycle(
    client: &dyn GcsApi,
    bucket: &str,
    id: &str,
    observed: &Bucket,
) -> Result<()> {
    let has_rules = |bucket: &Bucket| {
        bucket
            .lifecycle
            .as_ref()
            .and_then(|lifecycle| lifecycle.rule.as_ref())
            .is_some_and(|rules| !rules.is_empty())
    };
    if !has_rules(observed) {
        return Ok(());
    }
    // This is an owned bucket, not an account-level policy. Remove all lifecycle
    // actions without round-tripping incomplete models of foreign rule conditions.
    // Explicit [] is required: an empty lifecycle object preserves existing rules.
    client
        .update_bucket(
            bucket.to_string(),
            Bucket {
                lifecycle: Some(Lifecycle { rule: Some(vec![]) }),
                ..Default::default()
            },
        )
        .await
        .context(cloud_error(id))?;
    let confirmed = client
        .get_bucket(bucket.to_string())
        .await
        .context(cloud_error(id))?;
    if has_rules(&confirmed) {
        return Err(AlienError::new(ErrorData::CloudPlatformError {
            resource_id: Some(id.to_string()),
            message: "GCS still reports lifecycle rules on the retained bucket; retry before removing access".to_string(),
        }));
    }
    Ok(())
}

// Stop the whole lifecycle on this owned bucket, including noncurrent-version expiry
// and transitions. Rewriting the limited lifecycle model could silently drop provider
// fields. Never touch a shared account policy or a setup-owned/adopted bucket here.
async fn stop_s3_lifecycle(client: &dyn S3Api, bucket: &str, id: &str) -> Result<()> {
    match client.get_bucket_lifecycle_configuration(bucket).await {
        Ok(configuration) if configuration.rules.is_empty() => return Ok(()),
        Ok(_) => {}
        Err(error) if missing(&error) => return Ok(()),
        Err(error) => return Err(error.context(cloud_error(id))),
    }
    match client.delete_bucket_lifecycle(bucket).await {
        Ok(()) => {}
        Err(error) if missing(&error) => return Ok(()),
        Err(error) => return Err(error.context(cloud_error(id))),
    }
    // Confirm removal before revoking the access needed to repair it. S3 applies
    // lifecycle changes asynchronously; this readback is not an immediate expiry guarantee.
    match client.get_bucket_lifecycle_configuration(bucket).await {
        Ok(configuration) if configuration.rules.is_empty() => Ok(()),
        Err(error) if missing(&error) => Ok(()),
        Err(error) => Err(error.context(cloud_error(id))),
        Ok(_) => Err(AlienError::new(ErrorData::CloudPlatformError {
            resource_id: Some(id.to_string()),
            message: "S3 still reports lifecycle rules on the retained bucket; retry before removing access".to_string(),
        })),
    }
}

async fn revoke_s3_public_read(client: &dyn S3Api, bucket: &str, id: &str) -> Result<()> {
    let response = match client.get_bucket_policy(bucket).await {
        Ok(policy) => policy,
        Err(error)
            if matches!(
                error.error,
                Some(ClientError::RemoteResourceNotFound { .. })
            ) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error.context(cloud_error(id))),
    };
    let mut policy: Value = serde_json::from_str(&response.policy)
        .into_alien_error()
        .context(cloud_error(id))?;
    let statements = policy
        .get_mut("Statement")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| {
            invalid(
                id,
                "Bucket policy statements must be an array before public access can be revoked",
            )
        })?;
    let before = statements.len();
    // S3 accepts scalar and singleton-array fields and both anonymous principal
    // forms. Remove only this bucket's unconditional public GetObject grant;
    // keep conditions, deny statements and other workload principals intact.
    statements.retain(|statement| !is_public_read(statement, bucket));
    if statements.len() == before {
        return Ok(());
    }
    if statements.is_empty() {
        match client.delete_bucket_policy(bucket).await {
            Ok(()) => Ok(()),
            Err(error)
                if matches!(
                    error.error,
                    Some(ClientError::RemoteResourceNotFound { .. })
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error.context(cloud_error(id))),
        }
    } else {
        client
            .put_bucket_policy(bucket, &policy.to_string())
            .await
            .context(cloud_error(id))
    }
}

fn is_public_read(statement: &Value, bucket: &str) -> bool {
    let Some(fields) = statement.as_object() else {
        return false;
    };
    if fields.keys().any(|key| {
        !matches!(
            key.as_str(),
            "Sid" | "Effect" | "Principal" | "Action" | "Resource"
        )
    }) {
        return false;
    }
    let principal = &statement["Principal"];
    let public = singleton(principal, "*")
        || principal.as_object().is_some_and(|fields| {
            fields.len() == 1 && fields.get("AWS").is_some_and(|value| singleton(value, "*"))
        });
    statement["Effect"] == "Allow"
        && public
        && singleton(&statement["Action"], "s3:GetObject")
        && singleton(&statement["Resource"], &format!("arn:aws:s3:::{bucket}/*"))
}

fn singleton(value: &Value, expected: &str) -> bool {
    value.as_str() == Some(expected)
        || value
            .as_array()
            .is_some_and(|values| values.len() == 1 && values[0].as_str() == Some(expected))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use alien_aws_clients::{
        s3::{
            GetBucketPolicyOutput, LambdaFunctionConfiguration, MockS3Api,
            NotificationConfiguration, QueueConfiguration,
        },
        AwsClientConfigExt,
    };
    use alien_azure_clients::{blob_containers::MockBlobContainerApi, AzureClientConfigExt};
    use alien_core::{
        storage_notifications::aws_notification_id, AwsClientConfig, AzureClientConfig,
        AzureResourceGroup, AzureResourceGroupOutputs, GcpClientConfig, Queue, Resource,
        ResourceOutputs, StackResourceState, StorageNotification,
    };
    use alien_gcp_clients::{gcs::MockGcsApi, iam::IamPolicy, GcpClientConfigExt};
    use serde_json::json;

    use super::*;
    use crate::{MockPlatformServiceProvider, ResourceController};

    fn installed(platform: Platform, controller: Box<dyn ResourceController>) -> StackState {
        let mut state = StackState::new(platform);
        state.resource_prefix = "owned".into();
        let mut resource = StackResourceState::new_pending(
            "storage".into(),
            Resource::new(Storage::new("data".into()).public_read(true).build()),
            None,
            vec![],
        );
        resource.lifecycle = Some(ResourceLifecycle::Live);
        resource.status = ResourceStatus::Running;
        resource.set_internal_controller(Some(controller)).unwrap();
        state.resources.insert("data".into(), resource);
        serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn s3_retention_of_a_bucket_already_gone_completes_without_notification_writes() {
        // The notification configuration lives in the bucket, so a bucket deleted out of
        // band has nothing left to remove. Any notification call would hit an unset mock.
        let mut s3 = MockS3Api::new();
        s3.expect_get_bucket_tagging().times(1).returning(|name| {
            Err(AlienError::new(ClientError::RemoteResourceNotFound {
                resource_type: "bucket".into(),
                resource_name: name.into(),
            }))
        });
        let s3 = Arc::new(s3);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_s3_client()
            .returning(move |_| Ok(s3.clone()));
        let state = installed(
            Platform::Aws,
            Box::new(AwsStorageController {
                bucket_name: Some("owned-data".into()),
                notifications_managed: true,
                ..Default::default()
            }),
        );
        assert!(protect_retained_storage(
            &state,
            &["data".into()],
            &ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
            &provider,
            &ExternalBindings::default(),
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff,
        )
        .await
        .unwrap());
    }

    /// CloudFormation can't put an Id on a queue configuration; S3 assigns a random one.
    /// Retaining a setup-owned bucket must still remove exactly the entries setup wrote, or
    /// they keep pointing at the deployment's deleted queue. Hand-made entries stay, even
    /// one to the same queue with another filter.
    /// After lost state the notified queue may be missing from installed state. Retention
    /// can't recognise setup's rule entries then, but it must not be blocked: it removes the
    /// entries carrying our Id and keeps everything else.
    #[tokio::test]
    async fn s3_retention_without_the_notified_queue_falls_back_to_owned_ids() {
        let entry = |id: String, queue: &str| QueueConfiguration {
            id: Some(id),
            queue_arn: format!("arn:aws:sqs:us-east-1:123456789012:{queue}"),
            events: vec!["s3:ObjectCreated:*".into()],
            filter: None,
        };
        let ours = entry(aws_notification_id("owned", "data", 0), "owned-jobs");
        let unrecognised = entry("ZDI2MTI4NmYtM2Ex".into(), "owned-jobs");
        let document = NotificationConfiguration {
            queue_configurations: vec![ours, unrecognised.clone()],
            ..Default::default()
        };
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut api = MockS3Api::new();
        api.expect_get_bucket_tagging()
            .returning(|_| Ok(creator_tags(ResourceLifecycle::Frozen)));
        let current = document.clone();
        api.expect_get_bucket_notification_configuration()
            .returning(move |_| Ok(current.clone()));
        let sink = written.clone();
        api.expect_put_bucket_notification_configuration()
            .returning(move |_, document| {
                sink.lock().unwrap().push(document.clone());
                Ok(())
            });
        api.expect_get_bucket_lifecycle_configuration()
            .returning(|_| Ok(alien_aws_clients::s3::LifecycleConfiguration::default()));
        let api = Arc::new(api);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_s3_client()
            .returning(move |_| Ok(api.clone()));
        let mut state = installed(
            Platform::Aws,
            Box::new(AwsStorageController {
                bucket_name: Some("owned-data".into()),
                ..Default::default()
            }),
        );
        let resource = state.resources.get_mut("data").unwrap();
        resource.lifecycle = Some(ResourceLifecycle::Frozen);
        resource.config = Resource::new(
            Storage::new("data".into())
                .notifications(vec![StorageNotification::builder()
                    .queue((&Queue::new("jobs".into()).build()).into())
                    .build()])
                .build(),
        );
        assert!(protect_retained_storage(
            &state,
            &["data".into()],
            &ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
            &provider,
            &ExternalBindings::default(),
            &[ResourceLifecycle::Frozen],
            InitialSetupAuthority::ImportedHandoff,
        )
        .await
        .unwrap());
        let written = written.lock().unwrap();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].queue_configurations, [unrecognised]);
    }

    #[tokio::test]
    async fn s3_retention_of_setup_owned_bucket_removes_exactly_the_rules_setup_wrote() {
        let entry = |id: &str, queue: &str, prefix: &str| QueueConfiguration {
            id: Some(id.into()),
            queue_arn: format!("arn:aws:sqs:us-east-1:123456789012:{queue}"),
            events: vec!["s3:ObjectCreated:*".into()],
            filter: Some(alien_aws_clients::s3::NotificationFilter {
                key: alien_aws_clients::s3::S3KeyFilter {
                    filter_rules: vec![alien_aws_clients::s3::FilterRule {
                        name: "Prefix".into(),
                        value: prefix.into(),
                    }],
                },
            }),
        };
        let ours = "owned-jobs-Jobs-8Ox1f1kjoMGG";
        let document = NotificationConfiguration {
            queue_configurations: vec![
                entry("ZDI2MTI4NmYtM2ExYy00MDg2LWIy", ours, "in/"),
                entry("manual-same-queue", ours, "manual/"),
                entry("manual", "elsewhere", "in/"),
            ],
            lambda_function_configurations: vec![LambdaFunctionConfiguration {
                id: Some("worker".into()),
                lambda_function_arn: "arn:aws:lambda:us-east-1:123456789012:function:f".into(),
                events: vec!["s3:ObjectRemoved:*".into()],
                filter: None,
            }],
            ..Default::default()
        };
        for (lifecycle, expected_writes) in
            [(ResourceLifecycle::Frozen, 1), (ResourceLifecycle::Live, 0)]
        {
            let written = Arc::new(Mutex::new(Vec::new()));
            let mut api = MockS3Api::new();
            api.expect_get_bucket_tagging()
                .returning(move |_| Ok(creator_tags(lifecycle)));
            let current = document.clone();
            api.expect_get_bucket_notification_configuration()
                .returning(move |bucket| {
                    assert_eq!(bucket, "owned-data");
                    Ok(current.clone())
                });
            let sink = written.clone();
            api.expect_put_bucket_notification_configuration()
                .returning(move |_, document| {
                    sink.lock().unwrap().push(document.clone());
                    Ok(())
                });
            api.expect_get_bucket_lifecycle_configuration()
                .returning(|_| Ok(alien_aws_clients::s3::LifecycleConfiguration::default()));
            let api = Arc::new(api);
            let mut provider = MockPlatformServiceProvider::new();
            provider
                .expect_get_aws_s3_client()
                .returning(move |_| Ok(api.clone()));

            let mut state = StackState::new(Platform::Aws);
            state.resource_prefix = "owned".into();
            let queue = Queue::new("jobs".into()).build();
            let mut storage = StackResourceState::new_pending(
                "storage".into(),
                Resource::new(
                    Storage::new("data".into())
                        .notifications(vec![StorageNotification::builder()
                            .queue((&queue).into())
                            .prefix("in/".into())
                            .build()])
                        .build(),
                ),
                None,
                vec![],
            );
            storage.lifecycle = Some(lifecycle);
            storage.status = ResourceStatus::Running;
            storage
                .set_internal_controller(Some(Box::new(AwsStorageController {
                    bucket_name: Some("owned-data".into()),
                    ..Default::default()
                })))
                .unwrap();
            let mut jobs =
                StackResourceState::new_pending("queue".into(), Resource::new(queue), None, vec![]);
            jobs.lifecycle = Some(lifecycle);
            jobs.status = ResourceStatus::Running;
            jobs.set_internal_controller(Some(Box::new(AwsQueueController {
                queue_name: Some("owned-jobs-Jobs-8Ox1f1kjoMGG".into()),
                ..Default::default()
            })))
            .unwrap();
            state.resources.insert("data".into(), storage);
            state.resources.insert("jobs".into(), jobs);
            let state: StackState =
                serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();

            assert!(protect_retained_storage(
                &state,
                &["data".into()],
                &ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
                &provider,
                &ExternalBindings::default(),
                &[lifecycle],
                InitialSetupAuthority::ImportedHandoff,
            )
            .await
            .unwrap());
            let written = written.lock().unwrap();
            assert_eq!(written.len(), expected_writes, "{lifecycle:?}");
            if let Some(remaining) = written.first() {
                assert_eq!(
                    remaining.queue_configurations,
                    [
                        entry("manual-same-queue", ours, "manual/"),
                        entry("manual", "elsewhere", "in/")
                    ]
                );
                assert_eq!(
                    remaining.lambda_function_configurations,
                    document.lambda_function_configurations
                );
            }
        }
    }

    /// A setup-owned bucket carries the setup package's tags, not the runtime ones. Retention
    /// accepts exactly those for a Frozen bucket and refuses every other tag set with the same
    /// error before changing anything.
    #[tokio::test]
    async fn setup_owned_buckets_are_judged_by_setup_tags() {
        let setup = |prefix: &str| -> HashMap<String, String> {
            alien_core::setup_resource_tags(prefix, "data", Storage::RESOURCE_TYPE.as_ref())
                .into_iter()
                .collect()
        };
        for (tags, accepted) in [
            (setup("owned"), true),
            (alien_core::standard_resource_tags("owned", "data"), false),
            (setup("foreign"), false),
            (alien_core::standard_resource_tags("foreign", "data"), false),
            (HashMap::new(), false),
        ] {
            let mut api = MockS3Api::new();
            let listed = tags.clone();
            api.expect_get_bucket_tagging().returning(move |bucket| {
                assert_eq!(bucket, "owned-data");
                Ok(listed.clone())
            });
            api.expect_get_bucket_lifecycle_configuration()
                .times(usize::from(accepted))
                .returning(|_| Ok(alien_aws_clients::s3::LifecycleConfiguration::default()));
            let api = Arc::new(api);
            let mut provider = MockPlatformServiceProvider::new();
            provider
                .expect_get_aws_s3_client()
                .returning(move |_| Ok(api.clone()));
            let mut state = installed(
                Platform::Aws,
                Box::new(AwsStorageController {
                    bucket_name: Some("owned-data".into()),
                    ..Default::default()
                }),
            );
            let resource = state.resources.get_mut("data").unwrap();
            resource.lifecycle = Some(ResourceLifecycle::Frozen);
            resource.config = Resource::new(Storage::new("data".into()).build());
            let result = protect_retained_storage(
                &state,
                &["data".into()],
                &ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
                &provider,
                &ExternalBindings::default(),
                &[ResourceLifecycle::Live, ResourceLifecycle::Frozen],
                InitialSetupAuthority::ImportedHandoff,
            )
            .await;
            if accepted {
                result.unwrap_or_else(|error| panic!("{tags:?}: {error}"));
            } else {
                let error = result.expect_err("foreign or wrong-owner tags must be refused");
                assert_eq!(error.code, "RESOURCE_CONFIG_INVALID", "{tags:?}");
                assert!(error
                    .to_string()
                    .contains("Bucket ownership tags do not match the retained resource"));
            }
        }
    }

    /// The tags the creator of an "owned" deployment's "data" bucket wrote: the setup package
    /// for a Frozen bucket of an imported setup, the runtime for a Live one.
    fn creator_tags(lifecycle: ResourceLifecycle) -> HashMap<String, String> {
        match lifecycle {
            ResourceLifecycle::Frozen => {
                alien_core::setup_resource_tags("owned", "data", Storage::RESOURCE_TYPE.as_ref())
                    .into_iter()
                    .collect()
            }
            ResourceLifecycle::Live => alien_core::standard_resource_tags("owned", "data"),
        }
    }

    fn transient() -> AlienError<ClientError> {
        AlienError::new(ClientError::RemoteServiceUnavailable {
            message: "response lost".into(),
        })
    }

    #[tokio::test]
    async fn s3_retention_preserves_foreign_grants_and_recovers_lost_policy_response() {
        let public = json!({"Effect":"Allow", "Principal":"*", "Action":"s3:GetObject", "Resource":"arn:aws:s3:::owned-data/*"});
        let foreign = json!({"Sid":"ForeignWorkload", "Effect":"Allow", "Principal":{"AWS":"arn:aws:iam::123456789012:role/other"}, "Action":"s3:GetObject", "Resource":"arn:aws:s3:::owned-data/*"});
        let normalized_public = json!({"Sid":"PublicRead", "Effect":"Allow", "Principal":{"AWS":"*"}, "Action":["s3:GetObject"], "Resource":["arn:aws:s3:::owned-data/*"]});
        let conditional = json!({"Effect":"Allow", "Principal":"*", "Action":"s3:GetObject", "Resource":"arn:aws:s3:::owned-data/*", "Condition":{"ArnEquals":{"aws:PrincipalArn":"arn:aws:iam::123456789012:role/other"}}});
        let policy = Arc::new(Mutex::new(
            json!({"Version":"2012-10-17", "Statement":[public, normalized_public, foreign.clone(), conditional.clone()]}),
        ));
        let mut api = MockS3Api::new();
        api.expect_get_bucket_tagging()
            .times(4)
            .returning(|bucket| {
                assert_eq!(bucket, "owned-data");
                Ok(alien_core::standard_resource_tags("owned", "data"))
            });
        api.expect_get_bucket_lifecycle_configuration()
            .returning(|_| Ok(alien_aws_clients::s3::LifecycleConfiguration::default()));
        let read = policy.clone();
        api.expect_get_bucket_policy().times(4).returning(move |_| {
            Ok(GetBucketPolicyOutput {
                policy: read.lock().unwrap().to_string(),
            })
        });
        let write = policy.clone();
        api.expect_put_bucket_policy()
            .times(1)
            .returning(move |_, body| {
                *write.lock().unwrap() = serde_json::from_str(body).unwrap();
                Err(transient())
            });
        let api = Arc::new(api);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_s3_client()
            .returning(move |_| Ok(api.clone()));
        let state = installed(
            Platform::Aws,
            Box::new(AwsStorageController {
                bucket_name: Some("owned-data".into()),
                ..Default::default()
            }),
        );
        // A privacy update may have been interrupted before the provider mutation.
        let mut state = state;
        let entry = state.resources.get_mut("data").unwrap();
        entry.previous_config = Some(entry.config.clone());
        entry.config = Resource::new(Storage::new("data".into()).build());
        let original = serde_json::to_value(&state).unwrap();
        let client = ClientConfig::Aws(Box::new(AwsClientConfig::mock()));
        assert!(protect_retained_storage(
            &state,
            &["data".into()],
            &client,
            &provider,
            &ExternalBindings::default(),
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff
        )
        .await
        .is_err());
        for _ in 0..2 {
            let reloaded = serde_json::from_value(original.clone()).unwrap();
            assert!(protect_retained_storage(
                &reloaded,
                &["data".into()],
                &client,
                &provider,
                &ExternalBindings::default(),
                &[ResourceLifecycle::Live],
                InitialSetupAuthority::ImportedHandoff,
            )
            .await
            .unwrap());
            assert_eq!(serde_json::to_value(reloaded).unwrap(), original);
        }
        // A failed replacement can leave the old storage controller behind a
        // new declaration. Its previous config still owns retained data.
        let entry = state.resources.get_mut("data").unwrap();
        entry.config = Resource::new(alien_core::Vault::new("data".into()).build());
        let old_identity = entry.internal_state.clone();
        assert!(protect_retained_storage(
            &state,
            &["data".into()],
            &client,
            &provider,
            &ExternalBindings::default(),
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff,
        )
        .await
        .unwrap());
        assert_eq!(state.resources["data"].internal_state, old_identity);
        assert_eq!(
            policy.lock().unwrap()["Statement"],
            json!([foreign, conditional])
        );
    }

    #[tokio::test]
    async fn s3_lifecycle_removal_requires_readback_and_retries_without_redeleting() {
        let mut api = MockS3Api::new();
        let configuration = alien_aws_clients::s3::LifecycleConfiguration {
            rules: vec![alien_aws_clients::s3::LifecycleRule::builder()
                .status(alien_aws_clients::s3::LifecycleRuleStatus::Enabled)
                .filter(alien_aws_clients::s3::LifecycleRuleFilter::builder().build())
                .expiration(
                    alien_aws_clients::s3::LifecycleExpiration::builder()
                        .days(1)
                        .build(),
                )
                .build()],
            ..Default::default()
        };
        let mut sequence = mockall::Sequence::new();
        api.expect_get_bucket_lifecycle_configuration()
            .times(2)
            .in_sequence(&mut sequence)
            .returning(move |_| Ok(configuration.clone()));
        api.expect_get_bucket_lifecycle_configuration()
            .times(2)
            .in_sequence(&mut sequence)
            .returning(|_| {
                Err(AlienError::new(ClientError::RemoteResourceNotFound {
                    resource_type: "lifecycle".into(),
                    resource_name: "owned-data".into(),
                }))
            });
        api.expect_delete_bucket_lifecycle()
            .times(1)
            .returning(|name| {
                assert_eq!(name, "owned-data");
                Ok(())
            });
        assert!(stop_s3_lifecycle(&api, "owned-data", "data").await.is_err());
        stop_s3_lifecycle(&api, "owned-data", "data").await.unwrap();
        stop_s3_lifecycle(&api, "owned-data", "data").await.unwrap();
    }

    #[tokio::test]
    async fn gcs_lifecycle_removal_refuses_denied_patch_and_unconfirmed_readback() {
        for denied in [true, false] {
            let mut api = MockGcsApi::new();
            let observed = Bucket {
                lifecycle: Some(Lifecycle {
                    rule: Some(vec![alien_gcp_clients::gcs::LifecycleRule::default()]),
                }),
                ..Default::default()
            };
            api.expect_update_bucket()
                .times(1)
                .returning(move |_, patch| {
                    assert_eq!(
                        serde_json::to_value(&patch.lifecycle).unwrap(),
                        json!({"rule":[]})
                    );
                    assert!(
                        patch.labels.is_none(),
                        "lifecycle patch leaves labels alone"
                    );
                    if denied {
                        Err(AlienError::new(ClientError::RemoteAccessDenied {
                            resource_type: "bucket".into(),
                            resource_name: "owned-data".into(),
                            message: "permission denied".to_string(),
                        }))
                    } else {
                        Ok(patch)
                    }
                });
            let readback = observed.clone();
            api.expect_get_bucket()
                .times(usize::from(!denied))
                .returning(move |_| Ok(readback.clone()));
            assert!(stop_gcs_lifecycle(&api, "owned-data", "data", &observed)
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn private_gcs_lifecycle_removal_recovers_lost_response_without_changing_identity() {
        let active = Arc::new(Mutex::new(true));
        let mut api = MockGcsApi::new();
        let read = active.clone();
        api.expect_get_bucket().times(4).returning(move |name| {
            assert_eq!(name, "owned-data");
            Ok(Bucket {
                lifecycle: Some(Lifecycle {
                    rule: Some(if *read.lock().unwrap() {
                        vec![alien_gcp_clients::gcs::LifecycleRule::default()]
                    } else {
                        vec![]
                    }),
                }),
                labels: Some(
                    [("customer".to_owned(), "kept".to_owned())]
                        .into_iter()
                        .collect(),
                ),
                ..Default::default()
            })
        });
        let write = active.clone();
        api.expect_update_bucket()
            .times(1)
            .returning(move |name, patch| {
                assert_eq!(name, "owned-data");
                assert_eq!(
                    serde_json::to_value(&patch.lifecycle).unwrap(),
                    json!({"rule":[]})
                );
                assert!(patch.labels.is_none());
                *write.lock().unwrap() = false;
                Err(transient())
            });
        let api = Arc::new(api);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_gcp_gcs_client()
            .returning(move |_| Ok(api.clone()));
        let mut state = installed(
            Platform::Gcp,
            Box::new(GcpStorageController {
                bucket_name: Some("owned-data".into()),
                ..Default::default()
            }),
        );
        state.resources.get_mut("data").unwrap().config =
            Resource::new(Storage::new("data".into()).build());
        let original = serde_json::to_value(&state).unwrap();
        let client = ClientConfig::Gcp(Box::new(GcpClientConfig::mock()));
        assert!(protect_retained_storage(
            &state,
            &["data".into()],
            &client,
            &provider,
            &ExternalBindings::default(),
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff
        )
        .await
        .is_err());
        for phase in ["runtime", "handoff-pending", "handoff-ready"] {
            let reloaded = serde_json::from_value(original.clone()).unwrap();
            let result = protect_retained_storage(
                &reloaded,
                &["data".into()],
                &client,
                &provider,
                &ExternalBindings::default(),
                if phase == "runtime" {
                    &[ResourceLifecycle::Live]
                } else {
                    &[ResourceLifecycle::Live, ResourceLifecycle::Frozen]
                },
                InitialSetupAuthority::ImportedHandoff,
            )
            .await;
            assert_eq!(
                result.is_ok(),
                true,
                "confirmed lifecycle removal permits retention after reload"
            );
            assert_eq!(serde_json::to_value(reloaded).unwrap(), original);
        }
        assert!(!*active.lock().unwrap());
    }

    #[tokio::test]
    async fn s3_retention_accepts_verified_absence_but_refuses_access_denial() {
        for absent in [true, false] {
            let mut api = MockS3Api::new();
            api.expect_get_bucket_tagging()
                .times(1)
                .returning(move |_| {
                    Err(AlienError::new(if absent {
                        ClientError::RemoteResourceNotFound {
                            resource_type: "bucket".into(),
                            resource_name: "owned-data".into(),
                        }
                    } else {
                        ClientError::RemoteAccessDenied {
                            resource_type: "bucket".into(),
                            resource_name: "owned-data".into(),
                            message: "permission denied".to_string(),
                        }
                    }))
                });
            let api = Arc::new(api);
            let mut provider = MockPlatformServiceProvider::new();
            provider
                .expect_get_aws_s3_client()
                .returning(move |_| Ok(api.clone()));
            let state = installed(
                Platform::Aws,
                Box::new(AwsStorageController {
                    bucket_name: Some("owned-data".into()),
                    ..Default::default()
                }),
            );
            let original = serde_json::to_value(&state).unwrap();
            let result = protect_retained_storage(
                &state,
                &["data".into()],
                &ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
                &provider,
                &ExternalBindings::default(),
                &[ResourceLifecycle::Live],
                InitialSetupAuthority::ImportedHandoff,
            )
            .await;
            assert_eq!(result.is_ok(), absent);
            assert_eq!(serde_json::to_value(&state).unwrap(), original);
        }
    }

    #[tokio::test]
    async fn s3_retention_refuses_foreign_bucket_before_touching_policy() {
        let mut api = MockS3Api::new();
        api.expect_get_bucket_tagging()
            .times(1)
            .returning(|_| Ok(alien_core::standard_resource_tags("other", "data")));
        let api = Arc::new(api);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_s3_client()
            .returning(move |_| Ok(api.clone()));
        let state = installed(
            Platform::Aws,
            Box::new(AwsStorageController {
                bucket_name: Some("owned-data".into()),
                ..Default::default()
            }),
        );
        let error = protect_retained_storage(
            &state,
            &["data".into()],
            &ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
            &provider,
            &ExternalBindings::default(),
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "RESOURCE_CONFIG_INVALID");
    }

    #[tokio::test]
    async fn gcs_retention_keeps_ubla_conditions_members_and_retries_with_fresh_etag() {
        let private = json!({"role":"roles/storage.objectAdmin", "members":["serviceAccount:foreign@example.test"], "condition":{"title":"expiry","expression":"request.time < timestamp('2030-01-01T00:00:00Z')"}});
        let policy = Arc::new(Mutex::new(serde_json::from_value::<IamPolicy>(json!({"version":3,"etag":"first", "bindings":[private.clone(), {"role":"roles/storage.objectViewer", "members":["allUsers","user:owner@example.test"]}]})).unwrap()));
        let pap = Arc::new(Mutex::new(false));
        let mut api = MockGcsApi::new();
        let read = pap.clone();
        api.expect_get_bucket().times(3).returning(move |name| {
            assert_eq!(name, "owned-data");
            Ok(Bucket {
                iam_configuration: Some(IamConfiguration {
                    uniform_bucket_level_access: None,
                    public_access_prevention: Some(
                        if *read.lock().unwrap() {
                            "enforced"
                        } else {
                            "inherited"
                        }
                        .into(),
                    ),
                }),
                ..Default::default()
            })
        });
        let write = pap.clone();
        api.expect_update_bucket()
            .times(1)
            .returning(move |_, patch| {
                let iam = patch.iam_configuration.as_ref().unwrap();
                assert!(iam.uniform_bucket_level_access.is_none());
                assert_eq!(iam.public_access_prevention.as_deref(), Some("enforced"));
                *write.lock().unwrap() = true;
                Ok(patch)
            });
        let read = policy.clone();
        api.expect_get_bucket_iam_policy()
            .times(3)
            .returning(move |_| Ok(read.lock().unwrap().clone()));
        let write = policy.clone();
        let mut attempts = 0;
        api.expect_set_bucket_iam_policy()
            .times(2)
            .returning(move |_, mut proposed| {
                attempts += 1;
                let mut actual = write.lock().unwrap();
                assert_eq!(proposed.etag, actual.etag);
                if attempts == 1 {
                    // Concurrent administrator update rejected this stale write.
                    actual.etag = Some("second".into());
                    actual.bindings[0]
                        .members
                        .push("user:new@example.test".into());
                    return Err(transient());
                }
                proposed.etag = Some("third".into());
                *actual = proposed.clone();
                Ok(proposed)
            });
        let api = Arc::new(api);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_gcp_gcs_client()
            .returning(move |_| Ok(api.clone()));
        let state = installed(
            Platform::Gcp,
            Box::new(GcpStorageController {
                bucket_name: Some("owned-data".into()),
                ..Default::default()
            }),
        );
        let original = serde_json::to_value(&state).unwrap();
        let client = ClientConfig::Gcp(Box::new(GcpClientConfig::mock()));
        assert!(protect_retained_storage(
            &state,
            &["data".into()],
            &client,
            &provider,
            &ExternalBindings::default(),
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff
        )
        .await
        .is_err());
        for _ in 0..2 {
            let reloaded = serde_json::from_value(original.clone()).unwrap();
            assert!(protect_retained_storage(
                &reloaded,
                &["data".into()],
                &client,
                &provider,
                &ExternalBindings::default(),
                &[ResourceLifecycle::Live],
                InitialSetupAuthority::ImportedHandoff,
            )
            .await
            .unwrap());
            assert_eq!(serde_json::to_value(reloaded).unwrap(), original);
        }
        let actual = serde_json::to_value(policy.lock().unwrap().clone()).unwrap();
        assert_eq!(actual["bindings"][0]["condition"], private["condition"]);
        assert_eq!(
            actual["bindings"][0]["members"],
            json!([
                "serviceAccount:foreign@example.test",
                "user:new@example.test"
            ])
        );
        assert_eq!(
            actual["bindings"][1]["members"],
            json!(["user:owner@example.test"])
        );
    }

    #[tokio::test]
    async fn private_azure_container_cannot_finish_retention_with_enabled_expiry() {
        let mut state = installed(
            Platform::Azure,
            Box::new(AzureStorageController {
                container_name: Some("owned-data".into()),
                storage_account_name: Some("recorded-account".into()),
                ..Default::default()
            }),
        );
        state.resources.get_mut("data").unwrap().config =
            Resource::new(Storage::new("data".into()).build());
        let mut group = StackResourceState::new_pending(
            "infra/azure-resource-group".into(),
            Resource::new(AzureResourceGroup::new("default-resource-group".into()).build()),
            None,
            vec![],
        );
        group.outputs = Some(ResourceOutputs::new(AzureResourceGroupOutputs {
            name: "recorded-group".into(),
            location: "eastus".into(),
            resource_id: "/subscriptions/test/resourceGroups/recorded-group".into(),
        }));
        state
            .resources
            .insert("default-resource-group".into(), group);
        let original = serde_json::to_value(&state).unwrap();
        let mut api = MockBlobContainerApi::new();
        api.expect_get_blob_container()
            .times(1)
            .returning(|_, _, _| {
                Ok(BlobContainer {
                    properties: Some(ContainerProperties {
                        public_access: Some(ContainerPropertiesPublicAccess::None),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
            });
        api.expect_get_management_policy()
            .times(1)
            .returning(|group, account| {
                assert_eq!((group, account), ("recorded-group", "recorded-account"));
                Ok(
                    serde_json::from_value(json!({"properties":{"policy":{"rules":[{
                        "name":"expiry", "enabled":true, "type":"Lifecycle",
                        "definition":{"filters":{"blobTypes":["blockBlob"],"prefixMatch":["owned-data/"]},
                            "actions":{"version":{"delete":{"daysAfterCreationGreaterThan":1}}}}
                    }]}}}))
                    .unwrap(),
                )
            });
        let api = Arc::new(api);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_azure_blob_container_client()
            .returning(move |_| Ok(api.clone()));
        let reloaded = serde_json::from_value(original.clone()).unwrap();
        let error = protect_retained_storage(
            &reloaded,
            &["data".into()],
            &ClientConfig::Azure(Box::new(AzureClientConfig::mock())),
            &provider,
            &ExternalBindings::default(),
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "SETUP_RERUN_REQUIRED");
        assert_eq!(serde_json::to_value(&reloaded).unwrap(), original);
    }

    #[test]
    fn azure_retention_requires_disabled_applicable_deletes() {
        let now = chrono::Utc::now();
        let rule = json!({"name":"expiry", "enabled":true, "type":"Lifecycle",
            "definition":{"filters":{"blobTypes":["blockBlob"],"prefixMatch":["owned-data/"]},
            "actions":{"baseBlob":{"delete":{"daysAfterModificationGreaterThan":1}}}}});
        let mut policy = json!({"properties":{"lastModifiedTime": (now - chrono::Duration::hours(25)).to_rfc3339(),
            "policy":{"rules":[rule]}}});
        assert!(verify_azure_retention_policy(&policy, "owned-data", "data").is_err());
        assert!(verify_azure_retention_policy(&policy, "sibling", "data").is_ok());
        policy["properties"]["policy"]["rules"][0]["enabled"] = json!(false);
        assert!(verify_azure_retention_policy(&policy, "owned-data", "data").is_ok());
        for changed in [
            Value::Null,
            json!("invalid"),
            json!((now - chrono::Duration::hours(23)).to_rfc3339()),
        ] {
            policy["properties"]["lastModifiedTime"] = changed;
            assert!(verify_azure_retention_policy(&policy, "owned-data", "data").is_ok());
        }
        policy["properties"]["policy"]["rules"][0]["definition"]["actions"] =
            json!({"baseBlob":{"tierToCool":{"daysAfterModificationGreaterThan":1}}});
        assert!(verify_azure_retention_policy(&policy, "owned-data", "data").is_ok());
    }

    #[tokio::test]
    async fn azure_retention_only_changes_installed_container_and_retries_lost_response() {
        let mut state = installed(
            Platform::Azure,
            Box::new(AzureStorageController {
                container_name: Some("owned-data".into()),
                storage_account_name: Some("recorded-account".into()),
                ..Default::default()
            }),
        );
        let mut group = StackResourceState::new_pending(
            "infra/azure-resource-group".into(),
            Resource::new(AzureResourceGroup::new("default-resource-group".into()).build()),
            None,
            vec![],
        );
        group.outputs = Some(ResourceOutputs::new(AzureResourceGroupOutputs {
            name: "recorded-group".into(),
            location: "eastus".into(),
            resource_id: "/subscriptions/test/resourceGroups/recorded-group".into(),
        }));
        state
            .resources
            .insert("default-resource-group".into(), group);
        let private = Arc::new(Mutex::new(false));
        let mut api = MockBlobContainerApi::new();
        api.expect_get_management_policy().returning(|_, _| {
            Ok(serde_json::from_value(json!({"properties":{"policy":{"rules":[]}}})).unwrap())
        });
        let read = private.clone();
        api.expect_get_blob_container()
            .times(3)
            .returning(move |group, account, container| {
                assert_eq!(
                    (group, account, container),
                    ("recorded-group", "recorded-account", "owned-data")
                );
                Ok(BlobContainer {
                    properties: Some(ContainerProperties {
                        public_access: Some(if *read.lock().unwrap() {
                            ContainerPropertiesPublicAccess::None
                        } else {
                            ContainerPropertiesPublicAccess::Blob
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
            });
        let write = private.clone();
        api.expect_update_blob_container().times(1).returning(
            move |group, account, container, patch| {
                assert_eq!(
                    (group, account, container),
                    ("recorded-group", "recorded-account", "owned-data")
                );
                assert_eq!(
                    patch.properties.as_ref().unwrap().public_access,
                    Some(ContainerPropertiesPublicAccess::None)
                );
                *write.lock().unwrap() = true;
                Err(transient())
            },
        );
        let api = Arc::new(api);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_azure_blob_container_client()
            .returning(move |_| Ok(api.clone()));
        let client = ClientConfig::Azure(Box::new(AzureClientConfig::mock()));
        assert!(protect_retained_storage(
            &state,
            &["data".into()],
            &client,
            &provider,
            &ExternalBindings::default(),
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff
        )
        .await
        .is_err());
        let original = serde_json::to_value(&state).unwrap();
        for _ in 0..2 {
            let reloaded = serde_json::from_value(original.clone()).unwrap();
            assert!(protect_retained_storage(
                &reloaded,
                &["data".into()],
                &client,
                &provider,
                &ExternalBindings::default(),
                &[ResourceLifecycle::Live],
                InitialSetupAuthority::ImportedHandoff,
            )
            .await
            .unwrap());
            assert_eq!(serde_json::to_value(reloaded).unwrap(), original);
        }
        assert!(*private.lock().unwrap());
    }

    #[tokio::test]
    async fn adopted_external_storage_is_not_mutated_but_a_binding_cannot_hide_owned_storage() {
        let mut state = installed(Platform::Aws, Box::new(AwsStorageController::default()));
        let original_controller = state.resources["data"].internal_state.clone();
        state.resources.get_mut("data").unwrap().internal_state = None;
        let bindings = ExternalBindings(std::collections::HashMap::from([(
            "data".into(),
            alien_core::ExternalBinding::Storage(alien_core::StorageBinding::s3("foreign-bucket")),
        )]));
        let provider = MockPlatformServiceProvider::new();
        let client = ClientConfig::Aws(Box::new(AwsClientConfig::mock()));
        assert!(protect_retained_storage(
            &state,
            &["data".into()],
            &client,
            &provider,
            &bindings,
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff,
        )
        .await
        .unwrap());
        state.resources.get_mut("data").unwrap().internal_state = original_controller;
        assert!(protect_retained_storage(
            &state,
            &["data".into()],
            &client,
            &provider,
            &bindings,
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn frozen_gcs_lifecycle_remains_under_setup_authority() {
        let mut state = installed(
            Platform::Gcp,
            Box::new(GcpStorageController {
                bucket_name: Some("setup-data".into()),
                ..Default::default()
            }),
        );
        state.resources.get_mut("data").unwrap().lifecycle = Some(ResourceLifecycle::Frozen);
        let original = serde_json::to_value(&state).unwrap();
        assert!(protect_retained_storage(
            &state,
            &["data".into()],
            &ClientConfig::Gcp(Box::new(GcpClientConfig::mock())),
            &MockPlatformServiceProvider::new(),
            &ExternalBindings::default(),
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff,
        )
        .await
        .unwrap());
        assert_eq!(serde_json::to_value(state).unwrap(), original);
    }

    #[tokio::test]
    async fn frozen_and_explicit_erase_do_not_use_runtime_public_access_mutation() {
        let mut state = installed(Platform::Aws, Box::new(AwsStorageController::default()));
        state.resources.get_mut("data").unwrap().lifecycle = Some(ResourceLifecycle::Frozen);
        let provider = MockPlatformServiceProvider::new();
        let client = ClientConfig::Aws(Box::new(AwsClientConfig::mock()));
        assert!(protect_retained_storage(
            &state,
            &["data".into()],
            &client,
            &provider,
            &ExternalBindings::default(),
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff,
        )
        .await
        .unwrap());
        state.resources.get_mut("data").unwrap().lifecycle = Some(ResourceLifecycle::Live);
        assert!(protect_retained_storage(
            &state,
            &[],
            &client,
            &provider,
            &ExternalBindings::default(),
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff,
        )
        .await
        .unwrap());
        state.resources.get_mut("data").unwrap().lifecycle = None;
        assert!(protect_retained_storage(
            &state,
            &["data".into()],
            &client,
            &provider,
            &ExternalBindings::default(),
            &[ResourceLifecycle::Live],
            InitialSetupAuthority::ImportedHandoff
        )
        .await
        .is_err());
    }
}
