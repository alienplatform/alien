//! Explicit conversion from the generated manager SDK into binding domain types.
//!
//! Keep this boundary exhaustive: a manager schema change must fail compilation
//! until every new response or credential variant has an intentional mapping.

use alien_error::{AlienError, Context, IntoAlienError};
use alien_manager_api::types as manager_types;
use chrono::{DateTime, Utc};

use super::ResolvedRemoteBinding;
use crate::error::{ErrorData, Result};

impl ResolvedRemoteBinding {
    pub(super) fn from_manager_response(
        response: manager_types::ResolveBindingResponse,
        resource_id: &str,
    ) -> Result<Self> {
        let lease = match response {
            manager_types::ResolveBindingResponse::S3 {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteAwsCredentials::SessionCredentials {
                    access_key_id,
                    secret_access_key,
                    session_token,
                    expires_at: credential_expires_at,
                } = client_config.credentials;
                Self::S3 {
                    binding: alien_core::S3StorageBinding::bucket(binding.bucket_name),
                    client_config: Box::new(alien_core::AwsClientConfig {
                        account_id: client_config.account_id,
                        region: client_config.region,
                        credentials: alien_core::AwsCredentials::SessionCredentials {
                            access_key_id,
                            secret_access_key,
                            session_token,
                            expires_at: credential_expires_at,
                        },
                        service_overrides: None,
                    }),
                    expires_at: parse_manager_expiry(expires_at, &resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::Blob {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteAzureCredentials::AccessToken(token) =
                    client_config.credentials;
                let expires_at = parse_manager_expiry(expires_at, resource_id)?;
                let binding = alien_core::BlobStorageBinding {
                    account_name: binding.account_name.into(),
                    container_name: binding.container_name.into(),
                };
                Self::Blob {
                    binding,
                    client_config: Box::new(alien_core::AzureClientConfig {
                        subscription_id: client_config.subscription_id,
                        tenant_id: client_config.tenant_id,
                        region: client_config.region,
                        credentials: alien_core::AzureCredentials::AccessToken { token },
                        service_overrides: None,
                    }),
                    expires_at,
                }
            }
            manager_types::ResolveBindingResponse::Gcs {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteGcpCredentials::AccessToken(token) =
                    client_config.credentials;
                Self::Gcs {
                    binding: alien_core::GcsStorageBinding {
                        bucket_name: binding.bucket_name.into(),
                    },
                    client_config: Box::new(alien_core::GcpClientConfig {
                        project_id: client_config.project_id,
                        region: client_config.region,
                        credentials: alien_core::GcpCredentials::AccessToken {
                            token,
                            quota_project_id: None,
                        },
                        service_overrides: None,
                        project_number: client_config.project_number,
                    }),
                    expires_at: parse_manager_expiry(expires_at, &resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::Sqs {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteAwsCredentials::SessionCredentials {
                    access_key_id,
                    secret_access_key,
                    session_token,
                    expires_at: credential_expires_at,
                } = client_config.credentials;
                Self::Sqs {
                    binding: alien_core::SqsQueueBinding {
                        queue_url: binding.queue_url.into(),
                    },
                    client_config: Box::new(alien_core::AwsClientConfig {
                        account_id: client_config.account_id,
                        region: client_config.region,
                        credentials: alien_core::AwsCredentials::SessionCredentials {
                            access_key_id,
                            secret_access_key,
                            session_token,
                            expires_at: credential_expires_at,
                        },
                        service_overrides: None,
                    }),
                    expires_at: parse_manager_expiry(expires_at, resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::Pubsub {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteGcpCredentials::AccessToken(token) =
                    client_config.credentials;
                Self::Pubsub {
                    binding: alien_core::PubSubQueueBinding {
                        topic: binding.topic.into(),
                        subscription: binding.subscription.into(),
                    },
                    client_config: Box::new(alien_core::GcpClientConfig {
                        project_id: client_config.project_id,
                        region: client_config.region,
                        credentials: alien_core::GcpCredentials::AccessToken {
                            token,
                            quota_project_id: None,
                        },
                        service_overrides: None,
                        project_number: client_config.project_number,
                    }),
                    expires_at: parse_manager_expiry(expires_at, resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::Servicebus {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteAzureCredentials::AccessToken(token) =
                    client_config.credentials;
                Self::Servicebus {
                    binding: alien_core::ServiceBusQueueBinding {
                        namespace: binding.namespace.into(),
                        queue_name: binding.queue_name.into(),
                    },
                    client_config: Box::new(alien_core::AzureClientConfig {
                        subscription_id: client_config.subscription_id,
                        tenant_id: client_config.tenant_id,
                        region: client_config.region,
                        credentials: alien_core::AzureCredentials::AccessToken { token },
                        service_overrides: None,
                    }),
                    expires_at: parse_manager_expiry(expires_at, resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::Dynamodb {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteAwsCredentials::SessionCredentials {
                    access_key_id,
                    secret_access_key,
                    session_token,
                    expires_at: credential_expires_at,
                } = client_config.credentials;
                Self::Dynamodb {
                    binding: alien_core::DynamodbKvBinding {
                        table_name: binding.table_name.into(),
                        region: binding.region.into(),
                        endpoint_url: None,
                    },
                    client_config: Box::new(alien_core::AwsClientConfig {
                        account_id: client_config.account_id,
                        region: client_config.region,
                        credentials: alien_core::AwsCredentials::SessionCredentials {
                            access_key_id,
                            secret_access_key,
                            session_token,
                            expires_at: credential_expires_at,
                        },
                        service_overrides: None,
                    }),
                    expires_at: parse_manager_expiry(expires_at, resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::Firestore {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteGcpCredentials::AccessToken(token) =
                    client_config.credentials;
                Self::Firestore {
                    binding: alien_core::FirestoreKvBinding {
                        project_id: binding.project_id.into(),
                        database_id: binding.database_id.into(),
                        collection_name: binding.collection_name.into(),
                    },
                    client_config: Box::new(alien_core::GcpClientConfig {
                        project_id: client_config.project_id,
                        region: client_config.region,
                        credentials: alien_core::GcpCredentials::AccessToken {
                            token,
                            quota_project_id: None,
                        },
                        service_overrides: None,
                        project_number: client_config.project_number,
                    }),
                    expires_at: parse_manager_expiry(expires_at, resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::Tablestorage {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteAzureCredentials::AccessToken(token) =
                    client_config.credentials;
                Self::TableStorage {
                    binding: alien_core::TableStorageKvBinding {
                        resource_group_name: binding.resource_group_name.into(),
                        account_name: binding.account_name.into(),
                        table_name: binding.table_name.into(),
                    },
                    client_config: Box::new(alien_core::AzureClientConfig {
                        subscription_id: client_config.subscription_id,
                        tenant_id: client_config.tenant_id,
                        region: client_config.region,
                        credentials: alien_core::AzureCredentials::AccessToken { token },
                        service_overrides: None,
                    }),
                    expires_at: parse_manager_expiry(expires_at, resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::Kms {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteAwsCredentials::SessionCredentials {
                    access_key_id,
                    secret_access_key,
                    session_token,
                    expires_at: credential_expires_at,
                } = client_config.credentials;
                Self::Kms {
                    binding: alien_core::AwsKmsKeyBinding {
                        key_arn: binding.key_arn.into(),
                        region: binding.region.map(Into::into),
                    },
                    client_config: Box::new(alien_core::AwsClientConfig {
                        account_id: client_config.account_id,
                        region: client_config.region,
                        credentials: alien_core::AwsCredentials::SessionCredentials {
                            access_key_id,
                            secret_access_key,
                            session_token,
                            expires_at: credential_expires_at,
                        },
                        service_overrides: None,
                    }),
                    expires_at: parse_manager_expiry(expires_at, &resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::CloudKms {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteGcpCredentials::AccessToken(token) =
                    client_config.credentials;
                Self::CloudKms {
                    binding: alien_core::GcpCloudKmsKeyBinding {
                        crypto_key_name: binding.crypto_key_name.into(),
                    },
                    client_config: Box::new(alien_core::GcpClientConfig {
                        project_id: client_config.project_id,
                        region: client_config.region,
                        credentials: alien_core::GcpCredentials::AccessToken {
                            token,
                            quota_project_id: None,
                        },
                        service_overrides: None,
                        project_number: client_config.project_number,
                    }),
                    expires_at: parse_manager_expiry(expires_at, resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::KeyVaultKey {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteAzureCredentials::AccessToken(token) =
                    client_config.credentials;
                Self::KeyVaultKey {
                    binding: alien_core::AzureKeyVaultKeyBinding {
                        key_id: binding.key_id.into(),
                    },
                    client_config: Box::new(alien_core::AzureClientConfig {
                        subscription_id: client_config.subscription_id,
                        tenant_id: client_config.tenant_id,
                        region: client_config.region,
                        credentials: alien_core::AzureCredentials::AccessToken { token },
                        service_overrides: None,
                    }),
                    expires_at: parse_manager_expiry(expires_at, resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::Bedrock {
                resource_id,
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteAwsCredentials::SessionCredentials {
                    access_key_id,
                    secret_access_key,
                    session_token,
                    expires_at: credential_expires_at,
                } = client_config.credentials;
                let expires_at = parse_manager_expiry(expires_at, &resource_id)?;
                let binding = alien_core::BedrockAiBinding::new(binding.region)
                        .map_err(|message| {
                            AlienError::new(ErrorData::RemoteAccessFailed {
                                operation: format!(
                                    "read the Bedrock binding for remote binding '{resource_id}': {message}"
                                ),
                            })
                        })?;
                Self::Bedrock {
                    resource_id,
                    binding,
                    client_config: Box::new(alien_core::AwsClientConfig {
                        account_id: client_config.account_id,
                        region: client_config.region,
                        credentials: alien_core::AwsCredentials::SessionCredentials {
                            access_key_id,
                            secret_access_key,
                            session_token,
                            expires_at: credential_expires_at,
                        },
                        service_overrides: None,
                    }),
                    expires_at,
                }
            }
            manager_types::ResolveBindingResponse::Vertex {
                resource_id,
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteGcpCredentials::AccessToken(token) =
                    client_config.credentials;
                let expires_at = parse_manager_expiry(expires_at, &resource_id)?;
                Self::Vertex {
                    resource_id,
                    binding: alien_core::VertexAiBinding {
                        project: binding.project,
                        location: binding.location,
                    },
                    client_config: Box::new(alien_core::GcpClientConfig {
                        project_id: client_config.project_id,
                        region: client_config.region,
                        credentials: alien_core::GcpCredentials::AccessToken {
                            token,
                            quota_project_id: None,
                        },
                        service_overrides: None,
                        project_number: client_config.project_number,
                    }),
                    expires_at,
                }
            }
            manager_types::ResolveBindingResponse::Foundry {
                resource_id,
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteAzureCredentials::AccessToken(token) =
                    client_config.credentials;
                let expires_at = parse_manager_expiry(expires_at, &resource_id)?;
                Self::Foundry {
                    resource_id,
                    binding: alien_core::FoundryAiBinding {
                        endpoint: binding.endpoint,
                        account: binding.account,
                    },
                    client_config: Box::new(alien_core::AzureClientConfig {
                        subscription_id: client_config.subscription_id,
                        tenant_id: client_config.tenant_id,
                        region: client_config.region,
                        credentials: alien_core::AzureCredentials::AccessToken { token },
                        service_overrides: None,
                    }),
                    expires_at,
                }
            }
            manager_types::ResolveBindingResponse::SandboxAws {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteAwsCredentials::SessionCredentials {
                    access_key_id,
                    secret_access_key,
                    session_token,
                    expires_at: credential_expires_at,
                } = client_config.credentials;
                let preview_ports = binding
                    .preview_ports
                    .into_iter()
                    .map(|port| narrow_manager_number(port, "previewPorts", resource_id))
                    .collect::<Result<Vec<u16>>>()?;
                Self::SandboxAws {
                    binding: Box::new(alien_core::AwsSandboxBinding {
                        default_policy: None,
                        egress: None,
                        image_arn: alien_core::BindingValue::Value(binding.image_arn),
                        image_version: alien_core::BindingValue::Value(binding.image_version),
                        region: alien_core::BindingValue::Value(binding.region),
                        // The remote contract carries neither: the provider refuses an execution
                        // role outright, and reads egress from `allow_egress` against this list.
                        execution_role_arn: None,
                        egress_connector_arns: Vec::new(),
                        preview_ports,
                        idle_pause_seconds: binding
                            .idle_pause_seconds
                            .map(|seconds| {
                                narrow_manager_number(seconds, "idlePauseSeconds", resource_id)
                            })
                            .transpose()?,
                        max_lifetime_seconds: binding
                            .max_lifetime_seconds
                            .map(|seconds| {
                                narrow_manager_number(seconds, "maxLifetimeSeconds", resource_id)
                            })
                            .transpose()?,
                        allow_egress: binding.allow_egress,
                    }),
                    client_config: Box::new(alien_core::AwsClientConfig {
                        account_id: client_config.account_id,
                        region: client_config.region,
                        credentials: alien_core::AwsCredentials::SessionCredentials {
                            access_key_id,
                            secret_access_key,
                            session_token,
                            expires_at: credential_expires_at,
                        },
                        service_overrides: None,
                    }),
                    expires_at: parse_manager_expiry(expires_at, resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::SandboxAzure {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteAzureCredentials::AccessToken(token) =
                    client_config.credentials;
                // Checked rather than assumed, so a future manager change in what it refuses
                // still gets caught here. Checked before the binding is consumed so the refusal
                // can still name the group.
                let create_via_manager = binding.create_via_manager.unwrap_or(false);
                if !binding.allow_egress {
                    return Err(AlienError::new(ErrorData::RemoteAccessFailed {
                        operation: format!(
                            "read remote sandbox binding '{}': a remote sandbox must be declared \
                             with open egress",
                            binding.sandbox_group
                        ),
                    }));
                }
                Self::SandboxAzure {
                    binding: Box::new(alien_core::AzureSandboxBinding {
                        agent: binding.agent.unwrap_or(false),
                        default_policy: None,
                        sandbox_group: alien_core::BindingValue::Value(binding.sandbox_group),
                        data_plane_endpoint: alien_core::BindingValue::Value(
                            binding.data_plane_endpoint,
                        ),
                        region: alien_core::BindingValue::Value(binding.region),
                        resource_group: alien_core::BindingValue::Value(binding.resource_group),
                        disk_image: alien_core::BindingValue::Value(binding.disk_image),
                        egress: alien_core::SandboxEgress::Allow.into(),
                        idle_pause_seconds: binding
                            .idle_pause_seconds
                            .map(|seconds| {
                                narrow_manager_number(seconds, "idlePauseSeconds", resource_id)
                            })
                            .transpose()?,
                        cpu: binding.cpu.map(alien_core::BindingValue::Value),
                        memory: binding.memory.map(alien_core::BindingValue::Value),
                        disk: binding.disk.map(alien_core::BindingValue::Value),
                        // A remote caller gets neither: the manager refuses a remote sandbox that
                        // isn't open-egress, and preview is not offered through remote access.
                        max_lifetime_seconds: None,
                        preview_ports: Vec::new(),
                    }),
                    create_via_manager,
                    client_config: Box::new(alien_core::AzureClientConfig {
                        subscription_id: client_config.subscription_id,
                        tenant_id: client_config.tenant_id,
                        region: client_config.region,
                        credentials: alien_core::AzureCredentials::AccessToken { token },
                        service_overrides: None,
                    }),
                    expires_at: parse_manager_expiry(expires_at, resource_id)?,
                }
            }
            manager_types::ResolveBindingResponse::SandboxGcpAgentPlatform {
                binding,
                client_config,
                expires_at,
            } => {
                let manager_types::RemoteGcpCredentials::AccessToken(token) =
                    client_config.credentials;
                Self::SandboxGcpAgentPlatform {
                    binding: Box::new(alien_core::GcpAgentPlatformSandboxBinding {
                        default_policy: None,
                        egress: None,
                        engine: alien_core::BindingValue::Value(binding.engine),
                        template: alien_core::BindingValue::Value(binding.template),
                        region: alien_core::BindingValue::Value(binding.region),
                        max_lifetime_seconds: binding
                            .max_lifetime_seconds
                            .map(|seconds| {
                                narrow_manager_number(seconds, "maxLifetimeSeconds", resource_id)
                            })
                            .transpose()?,
                        // Absent from a manager older than the field: fail closed.
                        allow_egress: binding.allow_egress.unwrap_or(false),
                        preview_service_account: None,
                        preview_ports: Vec::new(),
                        private_endpoint: None,
                    }),
                    client_config: Box::new(alien_core::GcpClientConfig {
                        project_id: client_config.project_id,
                        region: client_config.region,
                        credentials: alien_core::GcpCredentials::AccessToken {
                            token,
                            quota_project_id: None,
                        },
                        service_overrides: None,
                        project_number: None,
                    }),
                    expires_at: parse_manager_expiry(expires_at, resource_id)?,
                }
            }
        };
        Ok(lease)
    }
}

/// Narrows one of the manager schema's `i32` fields, refusing the whole lease when it does not
/// fit. A truncated preview port would mint ingress for a port the declaration never named.
fn narrow_manager_number<T: TryFrom<i32>>(value: i32, field: &str, resource_id: &str) -> Result<T> {
    T::try_from(value).map_err(|_| {
        AlienError::new(ErrorData::RemoteAccessFailed {
            operation: format!(
                "read {field} value {value} for remote binding '{resource_id}': out of range"
            ),
        })
    })
}

fn parse_manager_expiry(expires_at: String, resource_id: &str) -> Result<DateTime<Utc>> {
    parse_manager_timestamp(&expires_at, "credential lease expiry", resource_id)
}

fn parse_manager_timestamp(
    timestamp: &str,
    field: &str,
    resource_id: &str,
) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(timestamp)
        .into_alien_error()
        .context(ErrorData::RemoteAccessFailed {
            operation: format!("parse {field} for remote binding '{resource_id}'"),
        })
        .map(|expires_at| expires_at.with_timezone(&Utc))
}
