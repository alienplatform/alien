//! Integration tests for `POST /v1/stack/import`.
//!
//! Drives the manager's stack-import handler through a manually-assembled
//! [`alien_manager::routes::AppState`] and `tower::ServiceExt::oneshot` so the
//! tests can exercise auth, idempotency, and importer dispatch without
//! spinning up an HTTP server.
//!
//! Each test rebuilds a fresh in-memory-style sqlite database, registers a
//! deployment group, mints a deployment-group token, and seeds a release whose
//! stack matches the resources we then import.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use http::header;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use alien_bindings::providers::{kv::local::LocalKv, storage::local::LocalStorage};
use alien_commands::dispatchers::NullCommandDispatcher;
use alien_commands::server::{CommandDispatcher, CommandRegistry, CommandServer};
use alien_commands::InMemoryCommandRegistry;
use alien_core::import::{
    ImportSourceKind, ImportedResource, KubernetesClusterImportData, StackImportRequest,
    StackImportResponse,
};
use alien_core::permissions::PermissionProfile;
use alien_core::{
    AwsEnvironmentInfo, AwsManagementConfig, AwsNetworkImportData,
    AwsRemoteStackManagementImportData, AwsServiceAccountImportData, AwsStorageImportData,
    AzureEnvironmentInfo, AzureManagementConfig, AzureRemoteStackManagementImportData,
    ComputePoolSelection, ComputeSettings, DeploymentState, DeploymentStatus, EnvironmentInfo,
    GcpEnvironmentInfo, GcpManagementConfig, GcpRemoteStackManagementImportData, HeartbeatsMode,
    KubernetesCluster, KubernetesClusterOwnership, KubernetesClusterProvider, ManagementConfig,
    Network, NetworkSettings, Platform, ReleaseInfo, RemoteStackManagement, ResourceLifecycle,
    ResourceStatus, RuntimeMetadata, ServiceAccount, Stack, StackResourceState, StackSettings,
    StackState, Storage, UpdatesMode, Worker, WorkerCode,
};
use alien_manager::auth::{verified_setup::VerifiedSetupImport, Authz};
use alien_manager::config::ManagerConfig;
use alien_manager::providers::{NullTelemetryBackend, OssAuthz};
use alien_manager::routes::registry_proxy::{
    CredentialCache, PullValidationCache, RegistryRoutingTable,
};
use alien_manager::routes::AppState;
use alien_manager::stores::sqlite::{
    SqliteDatabase, SqliteDeploymentStore, SqliteReleaseStore, SqliteSigningStore, SqliteTokenStore,
};
use alien_manager::traits::{
    AuthValidator, CreateDeploymentGroupParams, CreateDeploymentParams,
    CreateImportedDeploymentParams, CreateReleaseParams, CreateTokenParams, CredentialResolver,
    DeploymentGroupSetup, DeploymentRecord, DeploymentStore, ReconcileData, ReleaseStore,
    TelemetryBackend, TokenStore, TokenType,
};

// ---------------------------------------------------------------------------
// AppState assembly
// ---------------------------------------------------------------------------

/// Holds everything a test fixture pre-creates so the assertion phase can
/// inspect the database without going through HTTP again.
struct Fixture {
    state: AppState,
    db: Arc<SqliteDatabase>,
    deployment_store: Arc<dyn DeploymentStore>,
    token_store: Arc<dyn TokenStore>,
    deployment_group_id: String,
    /// Raw bearer token to send in the `Authorization` header.
    dg_token: String,
    /// Workspace-admin token (for negative auth tests).
    admin_token: String,
    release_id: Option<String>,
}

/// Build a fresh fixture: temp DB, seeded release matching the import payload,
/// and a deployment-group token for the caller.
async fn make_fixture(seeded_stack: Option<Stack>) -> Fixture {
    make_fixture_for_platform(Platform::Aws, seeded_stack).await
}

async fn make_fixture_for_platform(platform: Platform, seeded_stack: Option<Stack>) -> Fixture {
    make_fixture_with_group_inputs(platform, seeded_stack, HashMap::new()).await
}

async fn make_fixture_with_group_inputs(
    platform: Platform,
    seeded_stack: Option<Stack>,
    input_values: HashMap<String, serde_json::Value>,
) -> Fixture {
    // Use a temp directory because turso's WAL mode needs a real file path.
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("test.db");
    // Leak the tempdir so it survives until the test process exits.
    std::mem::forget(tmp);

    let db = Arc::new(
        SqliteDatabase::new(&db_path.to_string_lossy())
            .await
            .unwrap(),
    );
    let deployment_store: Arc<dyn DeploymentStore> =
        Arc::new(SqliteDeploymentStore::new(db.clone()).with_endpoint_source_ranges_enforced());
    let release_store: Arc<dyn ReleaseStore> = Arc::new(SqliteReleaseStore::new(db.clone()));
    let token_store: Arc<dyn TokenStore> = Arc::new(SqliteTokenStore::new(db.clone()));

    // --- Tokens ---------------------------------------------------------
    let admin_token = mint_token(&token_store, TokenType::Admin, "ax_admin_", None, None).await;

    // Deployment group + DG token.
    let dg = deployment_store
        .create_deployment_group(
            &alien_manager::auth::Subject::system(),
            CreateDeploymentGroupParams {
                name: "imported-group".to_string(),
                max_deployments: 100,
                setup: DeploymentGroupSetup {
                    input_values,
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();

    let dg_token = mint_token(
        &token_store,
        TokenType::DeploymentGroup,
        "ax_dg_",
        Some(dg.id.clone()),
        None,
    )
    .await;

    // --- Release --------------------------------------------------------
    let release_id = if let Some(stack) = seeded_stack {
        Some(
            release_store
                .create_release(
                    &alien_manager::auth::Subject::system(),
                    CreateReleaseParams {
                        project_id: "default".to_string(),
                        stacks: HashMap::from([(platform, stack)]),
                        git_commit_sha: None,
                        git_commit_ref: None,
                        git_commit_message: None,
                        signed_stacks: Default::default(),
                        setup_templates: Default::default(),
                    },
                )
                .await
                .unwrap()
                .id,
        )
    } else {
        None
    };

    // --- AppState plumbing ---------------------------------------------
    let auth_validator: Arc<dyn AuthValidator> = Arc::new(
        alien_manager::providers::token_db_validator::TokenDbValidator::new(token_store.clone()),
    );
    let authz: Arc<dyn Authz> = Arc::new(OssAuthz);
    let telemetry_backend: Arc<dyn TelemetryBackend> = Arc::new(NullTelemetryBackend);
    let credential_resolver: Arc<dyn CredentialResolver> = Arc::new(
        alien_manager::providers::local_credentials::LocalCredentialResolver::new(
            db_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| db_path.clone()),
        ),
    );

    // Command server stubs (not touched by the import path, but AppState
    // requires them).
    let kv_dir = db_path.parent().unwrap().join("kv");
    let storage_dir = db_path.parent().unwrap().join("storage");
    let kv: Arc<dyn alien_bindings::traits::Kv> =
        Arc::new(LocalKv::new(kv_dir.clone()).await.unwrap());
    let command_storage: Arc<dyn alien_bindings::traits::Storage> =
        Arc::new(LocalStorage::new(storage_dir.to_string_lossy().to_string()).unwrap());
    let command_dispatcher: Arc<dyn CommandDispatcher> = Arc::new(NullCommandDispatcher);
    let command_registry: Arc<dyn CommandRegistry> = Arc::new(InMemoryCommandRegistry::default());
    let command_server = Arc::new(CommandServer::new(
        kv.clone(),
        command_storage,
        command_dispatcher,
        command_registry,
        "http://localhost:0/v1".to_string(),
        b"test-signing-key".to_vec(),
    ));

    let state = AppState {
        deployment_store: deployment_store.clone(),
        release_store: release_store.clone(),
        project_store: Arc::new(alien_manager::providers::SingleWorkspaceProjects),
        token_store: token_store.clone(),
        auth_validator,
        authz,
        telemetry_backend,
        credential_resolver,
        command_server,
        config: Arc::new(ManagerConfig::default()),
        bindings_provider: None,
        target_bindings_providers: HashMap::new(),
        kv,
        http_client: reqwest::Client::new(),
        credential_cache: Arc::new(CredentialCache::new()),
        pull_validation_cache: Arc::new(PullValidationCache::new()),
        registry_routing_table: Arc::new(
            RegistryRoutingTable::new(vec![]).expect("empty routing table should build"),
        ),
        host_registrations: alien_infra::HostRegistrations::NONE,
        charts: None,
        runtime_identity: None,
        release_channels: None,
        signing: None,
        bundle_signing_key: None,
        bundle_sources: None,
        extension_bundles: None,
        log_buffer: std::sync::Arc::new(alien_manager::LogBuffer::new()),
        values: None,
        value_access: None,
        verify_limiter: std::sync::Arc::new(alien_manager::values::VerifyLimiter::default()),
    };

    Fixture {
        state,
        db,
        deployment_store,
        token_store,
        deployment_group_id: dg.id,
        dg_token,
        admin_token,
        release_id,
    }
}

async fn mint_token(
    token_store: &Arc<dyn TokenStore>,
    token_type: TokenType,
    prefix: &str,
    deployment_group_id: Option<String>,
    deployment_id: Option<String>,
) -> String {
    let raw = format!("{}{}", prefix, uuid::Uuid::new_v4().simple());
    let key_prefix = raw[..12.min(raw.len())].to_string();
    let key_hash = {
        let mut h = Sha256::new();
        h.update(raw.as_bytes());
        format!("{:x}", h.finalize())
    };
    token_store
        .create_token(CreateTokenParams {
            token_type,
            key_prefix,
            key_hash,
            deployment_group_id,
            deployment_id,
        })
        .await
        .unwrap();
    raw
}

// ---------------------------------------------------------------------------
// Request helpers
// ---------------------------------------------------------------------------

/// Build a `StackImportRequest` body for an AWS S3 import. The stack must
/// register a Storage resource at the same `id` (`assets` by default).
fn aws_s3_import_request(
    deployment_name: &str,
    region: &str,
    resource_id: &str,
    bucket: &str,
) -> StackImportRequest {
    StackImportRequest {
        setup_import_format_version: 1,
        deployment_group_token: "ignored".to_string(),
        deployment_name: deployment_name.to_string(),
        resource_prefix: deployment_name.to_string(),
        source_kind: Some(ImportSourceKind::CloudFormation),
        setup_metadata: None,
        release_id: None,
        platform: Platform::Aws,
        base_platform: None,
        region: region.to_string(),
        setup_target: "aws".to_string(),
        setup_fingerprint: "test".to_string(),
        setup_fingerprint_version: 1,
        stack_settings: StackSettings::default(),
        management_config: Some(ManagementConfig::Aws(AwsManagementConfig {
            managing_role_arn: "arn:aws:iam::123456789012:role/AlienManager".to_string(),
        })),
        input_values: Default::default(),
        accepts_short_lived_deployment_token: false,
        resources: vec![
            ImportedResource {
                id: resource_id.to_string(),
                resource_type: alien_core::Storage::RESOURCE_TYPE.into(),
                import_data: serde_json::to_value(AwsStorageImportData {
                    bucket_name: bucket.to_string(),
                    bucket_arn: format!("arn:aws:s3:::{}", bucket),
                })
                .unwrap(),
            },
            ImportedResource {
                id: "management".to_string(),
                resource_type: RemoteStackManagement::RESOURCE_TYPE.into(),
                import_data: serde_json::to_value(AwsRemoteStackManagementImportData {
                    permissions_boundary_arn: None,
                    permissions_boundary_document: None,
                    role_name: "AlienManager".to_string(),
                    role_arn: "arn:aws:iam::123456789012:role/AlienManager".to_string(),
                    management_permissions_applied: true,
                    remote_bindings_role_arn: None,
                })
                .unwrap(),
            },
        ],
    }
}

/// Build a Stack with one Storage resource matching `aws_s3_import_request`.
trait AddExtraStorage {
    fn add_extra_storage(self, resource_id: &str) -> Self;
}

impl AddExtraStorage for Stack {
    fn add_extra_storage(mut self, resource_id: &str) -> Self {
        let entry = stack_with_storage(resource_id).resources[resource_id].clone();
        self.resources.insert(resource_id.to_string(), entry);
        self
    }
}

fn stack_with_storage(resource_id: &str) -> Stack {
    Stack::new("imported".to_string())
        .add(
            Storage::new(resource_id.to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .build()
}

fn source_stack_without_setup_resources() -> Stack {
    Stack::new("imported".to_string()).build()
}

fn stack_with_worker(resource_id: &str) -> Stack {
    Stack::new("imported".to_string())
        .permission(
            "execution",
            PermissionProfile::new().global(["worker/execute"]),
        )
        .add(
            ServiceAccount::new("execution-sa".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            Worker::new(resource_id.to_string())
                .code(WorkerCode::Image {
                    image: "public.ecr.aws/lambda/provided:al2023".to_string(),
                })
                .permissions("execution".to_string())
                .build(),
            ResourceLifecycle::Live,
        )
        .build()
}

fn aws_remote_management_import_request(
    deployment_name: &str,
    region: &str,
    resource_id: &str,
    account_id: &str,
) -> StackImportRequest {
    StackImportRequest {
        setup_import_format_version: 1,
        deployment_group_token: "ignored".to_string(),
        deployment_name: deployment_name.to_string(),
        resource_prefix: deployment_name.to_string(),
        source_kind: Some(ImportSourceKind::CloudFormation),
        setup_metadata: None,
        release_id: None,
        platform: Platform::Aws,
        base_platform: None,
        region: region.to_string(),
        setup_target: "aws".to_string(),
        setup_fingerprint: "test".to_string(),
        setup_fingerprint_version: 1,
        stack_settings: StackSettings::default(),
        management_config: Some(ManagementConfig::Aws(AwsManagementConfig {
            managing_role_arn: "arn:aws:iam::123456789012:role/AlienManager".to_string(),
        })),
        input_values: Default::default(),
        accepts_short_lived_deployment_token: false,
        resources: vec![ImportedResource {
            id: resource_id.to_string(),
            resource_type: RemoteStackManagement::RESOURCE_TYPE.into(),
            import_data: serde_json::to_value(AwsRemoteStackManagementImportData {
                permissions_boundary_arn: None,
                permissions_boundary_document: None,
                role_name: format!("{deployment_name}-management"),
                role_arn: format!("arn:aws:iam::{account_id}:role/{deployment_name}-management"),
                remote_bindings_role_arn: None,
                management_permissions_applied: true,
            })
            .unwrap(),
        }],
    }
}

fn eks_cluster_import_request(deployment_name: &str, region: &str) -> StackImportRequest {
    StackImportRequest {
        setup_import_format_version: 1,
        deployment_group_token: "ignored".to_string(),
        deployment_name: deployment_name.to_string(),
        resource_prefix: deployment_name.to_string(),
        source_kind: Some(ImportSourceKind::Terraform),
        setup_metadata: None,
        release_id: None,
        platform: Platform::Kubernetes,
        base_platform: Some(Platform::Aws),
        region: region.to_string(),
        setup_target: "kubernetes:aws:terraform-helm".to_string(),
        setup_fingerprint: "test".to_string(),
        setup_fingerprint_version: 1,
        stack_settings: StackSettings::default(),
        management_config: Some(ManagementConfig::Aws(AwsManagementConfig {
            managing_role_arn: "arn:aws:iam::123456789012:role/AlienManager".to_string(),
        })),
        input_values: Default::default(),
        accepts_short_lived_deployment_token: false,
        resources: vec![
            // Managed EKS setup owns the shared cloud network alongside the cluster.
            ImportedResource {
                id: "default-network".to_string(),
                resource_type: Network::RESOURCE_TYPE.into(),
                import_data: serde_json::to_value(AwsNetworkImportData {
                    vpc_id: Some("vpc-0123456789abcdef0".to_string()),
                    cidr_block: Some("10.0.0.0/16".to_string()),
                    internet_gateway_id: None,
                    nat_gateway_id: None,
                    eip_allocation_id: None,
                    egress_public_ips: Vec::new(),
                    sandbox_network: None,
                    public_subnet_ids: vec![
                        "subnet-public-a".to_string(),
                        "subnet-public-b".to_string(),
                    ],
                    private_subnet_ids: vec![
                        "subnet-private-a".to_string(),
                        "subnet-private-b".to_string(),
                    ],
                    public_route_table_id: None,
                    private_route_table_id: None,
                    security_group_id: Some("sg-0123456789abcdef0".to_string()),
                    availability_zones: vec!["us-east-1a".to_string(), "us-east-1b".to_string()],
                    subnets_by_failure_domain: Default::default(),
                    is_byo_vpc: false,
                })
                .unwrap(),
            },
            ImportedResource {
                id: "kubernetes".to_string(),
                resource_type: KubernetesCluster::RESOURCE_TYPE.into(),
                import_data: serde_json::to_value(KubernetesClusterImportData {
                    provider: KubernetesClusterProvider::Eks,
                    ownership: KubernetesClusterOwnership::Managed,
                    namespace: "alien-e2e".to_string(),
                    cluster_name: Some("alien-e2e".to_string()),
                    cluster_id: None,
                    cloud_metadata_ready: Some(true),
                    azure_application_gateway_for_containers: None,
                })
                .unwrap(),
            },
            ImportedResource {
                id: "execution-sa".to_string(),
                resource_type: ServiceAccount::RESOURCE_TYPE.into(),
                import_data: serde_json::to_value(AwsServiceAccountImportData {
                    role_name: format!("{deployment_name}-execution"),
                    role_arn: format!("arn:aws:iam::123456789012:role/{deployment_name}-execution"),
                    stack_permissions_applied: true,
                })
                .unwrap(),
            },
            ImportedResource {
                id: "management".to_string(),
                resource_type: RemoteStackManagement::RESOURCE_TYPE.into(),
                import_data: serde_json::to_value(AwsRemoteStackManagementImportData {
                    permissions_boundary_arn: None,
                    permissions_boundary_document: None,
                    role_name: format!("{deployment_name}-management"),
                    role_arn: format!(
                        "arn:aws:iam::123456789012:role/{deployment_name}-management"
                    ),
                    remote_bindings_role_arn: None,
                    management_permissions_applied: true,
                })
                .unwrap(),
            },
        ],
    }
}

fn gcp_remote_management_import_request(
    deployment_name: &str,
    region: &str,
    resource_id: &str,
    project_id: &str,
    project_number: Option<&str>,
) -> StackImportRequest {
    let mut request = StackImportRequest {
        setup_import_format_version: 1,
        deployment_group_token: "ignored".to_string(),
        deployment_name: deployment_name.to_string(),
        resource_prefix: deployment_name.to_string(),
        source_kind: Some(ImportSourceKind::Terraform),
        setup_metadata: None,
        release_id: None,
        platform: Platform::Gcp,
        base_platform: None,
        region: region.to_string(),
        setup_target: "gcp".to_string(),
        setup_fingerprint: "test".to_string(),
        setup_fingerprint_version: 1,
        stack_settings: StackSettings::default(),
        management_config: Some(ManagementConfig::Gcp(GcpManagementConfig {
            federation_trust: None,
            service_account_email: "manager@example.iam.gserviceaccount.com".to_string(),
        })),
        input_values: Default::default(),
        accepts_short_lived_deployment_token: false,
        resources: vec![ImportedResource {
            id: resource_id.to_string(),
            resource_type: RemoteStackManagement::RESOURCE_TYPE.into(),
            import_data: serde_json::to_value(GcpRemoteStackManagementImportData {
                federation: {
                    let scope = alien_core::GcpFederationScope {
                        deployment_id: "dep_pending_fixture".into(),
                    };
                    alien_core::GcpFederationAccess {
                        project_number: project_number.unwrap_or("123456789012").into(),
                        pool_id: scope
                            .pool_id(&RemoteStackManagement::RESOURCE_TYPE)
                            .unwrap(),
                        provider_id: "manager".into(),
                        service_account_email: format!(
                            "{deployment_name}-management@{project_id}.iam.gserviceaccount.com"
                        ),
                        assertion_audience: scope
                            .assertion_audience(&RemoteStackManagement::RESOURCE_TYPE)
                            .unwrap(),
                        trust: alien_core::GcpFederationTrust {
                            issuer: "https://accounts.google.com".into(),
                            subject: "1234567890".into(),
                        },
                    }
                },
                project_id: project_id.to_string(),
                project_number: project_number.map(ToString::to_string),
                service_account_email: format!(
                    "{deployment_name}-management@{project_id}.iam.gserviceaccount.com"
                ),
                service_account_unique_id: "1234567890".to_string(),
                management_permissions_applied: true,
            })
            .unwrap(),
        }],
    };
    for (id, service) in [
        ("enable-iam", "iam.googleapis.com"),
        (
            "enable-cloud-resource-manager",
            "cloudresourcemanager.googleapis.com",
        ),
        ("enable-iam-credentials", "iamcredentials.googleapis.com"),
        ("enable-security-token-service", "sts.googleapis.com"),
    ] {
        request.resources.push(ImportedResource {
            id: id.into(), resource_type: alien_core::ServiceActivation::RESOURCE_TYPE,
            import_data: serde_json::json!({ "projectId": project_id, "serviceName": service, "activated": true }),
        });
    }
    request
}

fn azure_remote_management_import_request(
    deployment_name: &str,
    region: &str,
    resource_id: &str,
    subscription_id: &str,
    tenant_id: &str,
) -> StackImportRequest {
    StackImportRequest {
        setup_import_format_version: 1,
        deployment_group_token: "ignored".to_string(),
        deployment_name: deployment_name.to_string(),
        resource_prefix: deployment_name.to_string(),
        source_kind: Some(ImportSourceKind::Terraform),
        setup_metadata: None,
        release_id: None,
        platform: Platform::Azure,
        base_platform: None,
        region: region.to_string(),
        setup_target: "azure".to_string(),
        setup_fingerprint: "test".to_string(),
        setup_fingerprint_version: 1,
        stack_settings: StackSettings::default(),
        management_config: Some(ManagementConfig::Azure(AzureManagementConfig {
            managing_tenant_id: tenant_id.to_string(),
            oidc_issuer: "https://issuer.example".to_string(),
            oidc_subject: "system:serviceaccount:alien:manager".to_string(),
        })),
        input_values: Default::default(),
        accepts_short_lived_deployment_token: false,
        resources: vec![ImportedResource {
                id: resource_id.to_string(),
                resource_type: RemoteStackManagement::RESOURCE_TYPE.into(),
                import_data: serde_json::to_value(AzureRemoteStackManagementImportData {
                    subscription_id: subscription_id.to_string(),
                    resource_group: format!("{deployment_name}-rg"),
                    tenant_id: tenant_id.to_string(),
                    identity_id: format!(
                        "/subscriptions/{subscription_id}/resourceGroups/{deployment_name}-rg/providers/Microsoft.ManagedIdentity/userAssignedIdentities/{deployment_name}-management"
                    ),
                    principal_id: "00000000-0000-0000-0000-000000000001".to_string(),
                    client_id: "00000000-0000-0000-0000-000000000002".to_string(),
                    remote_bindings_identity_id: None,
                    remote_bindings_client_id: None,
                    management_permissions_applied: true,
                })
                .unwrap(),
            }],
    }
}

async fn post_import(
    fixture: &Fixture,
    bearer: Option<&str>,
    body: &StackImportRequest,
) -> (StatusCode, serde_json::Value) {
    post_import_json(fixture, bearer, serde_json::to_value(body).unwrap()).await
}

/// Registers `body` as a manager does that verified the setup itself: against the release the
/// deployment is set to.
async fn import_verified(
    fixture: &Fixture,
    deployment: &DeploymentRecord,
    body: &StackImportRequest,
) -> (StatusCode, serde_json::Value) {
    let mut request = body.clone();
    request.deployment_group_token.clear();
    request.release_id = deployment
        .desired_release_id
        .clone()
        .or(deployment.current_release_id.clone());
    let now = chrono::Utc::now().timestamp_millis();
    let authority = VerifiedSetupImport {
        workspace_id: deployment.workspace_id.clone(),
        project_id: deployment.project_id.clone(),
        deployment_id: deployment.id.clone(),
        release_id: request.release_id.clone().expect("the deployment's release"),
        binding_revision: 1,
        intent_digest: VerifiedSetupImport::request_digest(&request).unwrap(),
        verified_at: now,
        expires_at: now + 300_000,
    };
    let response = alien_manager::routes::stack::stack_import_verified(
        fixture.state.clone(),
        authority,
        request,
    )
    .await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

async fn post_import_json(
    fixture: &Fixture,
    bearer: Option<&str>,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let router = alien_manager::routes::stack::router().with_state(fixture.state.clone());

    let mut req = Request::builder()
        .method("POST")
        .uri("/v1/stack/import")
        .header(header::CONTENT_TYPE, "application/json");

    if let Some(token) = bearer {
        req = req.header(header::AUTHORIZATION, format!("Bearer {}", token));
    }

    let request = req
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();

    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let json = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
    };
    (status, json)
}

async fn post_sync(
    fixture: &Fixture,
    bearer: &str,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let router = alien_manager::routes::sync::router().with_state(fixture.state.clone());

    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();

    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let json = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
    };
    (status, json)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn import_response_and_saved_state_preserve_resource_metadata() {
    let mut stack = stack_with_storage("assets");
    let entry = stack.resources.get_mut("assets").unwrap();
    entry.display_name = Some("Application assets".to_string());
    entry.description = Some("Stores uploaded documents".to_string());
    let fixture = make_fixture(Some(stack)).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {:#}", json);
    let response: StackImportResponse = serde_json::from_value(json).unwrap();
    let imported = response.stack_state.resources.get("assets").unwrap();
    assert_eq!(imported.display_name.as_deref(), Some("Application assets"));
    assert_eq!(
        imported.description.as_deref(),
        Some("Stores uploaded documents")
    );
    assert_eq!(imported.status, ResourceStatus::Running);
    assert_eq!(imported.lifecycle, Some(ResourceLifecycle::Frozen));

    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &response.deployment_id,
        )
        .await
        .unwrap()
        .expect("imported deployment must persist");
    let saved = persisted.stack_state.expect("imported state must persist");
    let saved_resource = saved.resources.get("assets").unwrap();
    assert_eq!(saved_resource.display_name, imported.display_name);
    assert_eq!(saved_resource.description, imported.description);
}

#[tokio::test]
async fn happy_path_creates_imported_deployment() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {:#}", json);

    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();
    assert!(parsed.deployment_id.starts_with("dep_"));
    let resources = &parsed.stack_state.resources;
    assert_eq!(resources.len(), 2);
    let imported = resources.get("assets").expect("resource id round-trips");
    assert_eq!(
        imported.status,
        ResourceStatus::Running,
        "storage imports are already at their controller terminal state"
    );

    // Persistence-side check: the SQLite store has the row with the
    // setup-handoff status, the caller-supplied name, and stack_state populated.
    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    assert_eq!(persisted.status, "provisioning");
    assert_eq!(
        persisted.import_source,
        Some(ImportSourceKind::CloudFormation)
    );
    assert_eq!(
        persisted.name, "acme-prod",
        "deployment name must round-trip from the request body"
    );
    assert!(
        persisted.stack_state.is_some(),
        "stack_state must round-trip through SQLite"
    );
    let runtime_metadata = persisted
        .runtime_metadata
        .as_ref()
        .expect("runtime_metadata must be persisted");
    let prepared_stack = runtime_metadata
        .prepared_stack
        .as_ref()
        .expect("prepared_stack must be persisted for imported provisioning");
    assert_eq!(prepared_stack.id, "imported");
    assert!(
        prepared_stack.resources.contains_key("assets"),
        "prepared_stack must come from the release stack used for import"
    );
    assert_eq!(persisted.deployment_group_id, fixture.deployment_group_id);
    assert!(
        persisted.desired_release_id.is_some(),
        "imported deployment must target the release that produced it"
    );
    let deployment_token = persisted
        .deployment_token
        .as_ref()
        .expect("imported deployments must persist a deployment token for proxy pulls");
    let token_hash = {
        let mut h = Sha256::new();
        h.update(deployment_token.as_bytes());
        format!("{:x}", h.finalize())
    };
    let token_record = fixture
        .token_store
        .validate_token(&token_hash)
        .await
        .unwrap()
        .expect("deployment token must be registered for proxy auth");
    assert_eq!(token_record.token_type, TokenType::Deployment);
    assert_eq!(
        token_record.deployment_id.as_deref(),
        Some(parsed.deployment_id.as_str())
    );
}

#[tokio::test]
async fn deployment_token_reimports_only_its_own_setup_without_bootstrap_token() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let first: StackImportResponse = serde_json::from_value(json).unwrap();
    let token = first
        .deployment_token
        .as_deref()
        .expect("deployment credential");

    let hash = format!("{:x}", Sha256::digest(fixture.dg_token.as_bytes()));
    let bootstrap = fixture
        .token_store
        .validate_token(&hash)
        .await
        .unwrap()
        .unwrap();
    fixture
        .token_store
        .delete_token(&bootstrap.id)
        .await
        .unwrap();
    let (status, _) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, json) = post_import(&fixture, Some(token), &body).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    let replay: StackImportResponse = serde_json::from_value(json).unwrap();
    assert_eq!(replay.deployment_id, first.deployment_id);
    assert_eq!(replay.deployment_token, first.deployment_token);

    let mut other = body;
    other.deployment_name = "another-deployment".to_string();
    let (status, json) = post_import(&fixture, Some(token), &other).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{json:#}");
    assert!(fixture
        .deployment_store
        .get_deployment_by_name(
            &alien_manager::auth::Subject::system(),
            &fixture.deployment_group_id,
            "another-deployment"
        )
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn deployment_token_activates_its_pending_setup_reservation() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let release_id = fixture.release_id.clone().expect("fixture has a release");
    let reserved = fixture
        .deployment_store
        .create_with_state(
            &alien_manager::auth::Subject::system(),
            CreateImportedDeploymentParams {
                name: "acme-reserved".to_string(),
                deployment_group_id: fixture.deployment_group_id.clone(),
                platform: Platform::Aws,
                deployment_protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                base_platform: None,
                stack_settings: StackSettings::default(),
                stack_state: StackState::new(Platform::Aws),
                environment_info: None,
                runtime_metadata: RuntimeMetadata::default(),
                status: "pending".to_string(),
                current_release_id: None,
                desired_release_id: None,
                import_source: Some(ImportSourceKind::CloudFormation),
                setup_metadata: Some(serde_json::json!({
                    "setupReservation": { "releaseId": release_id.clone() }
                })),
                setup_target: "aws".to_string(),
                setup_fingerprint: "test".to_string(),
                setup_fingerprint_version: 1,
                deployment_token: None,
                management_config: None,
                input_values: Default::default(),
            },
        )
        .await
        .unwrap();
    let deployment_token = mint_token(
        &fixture.token_store,
        TokenType::Deployment,
        "ax_dep_",
        None,
        Some(reserved.id.clone()),
    )
    .await;

    let mut body = aws_s3_import_request("acme-reserved", "us-east-1", "assets", "acme-imports");
    let selected_compute = ComputeSettings {
        containers: Default::default(),
        pools: HashMap::from([(
            "general".to_string(),
            ComputePoolSelection::Fixed {
                machines: 1,
                machine: Some("t4g.medium".to_string()),
                failure_domains: None,
                data_disk_gib: None,
            },
        )]),
    };
    body.stack_settings.compute = Some(selected_compute.clone());
    let (status, json) = post_import(&fixture, Some(&deployment_token), &body).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    let response: StackImportResponse = serde_json::from_value(json).unwrap();
    assert_eq!(
        response.deployment_token.as_deref(),
        Some(deployment_token.as_str()),
        "activation must return the authenticated deployment credential for Terraform state"
    );

    let activated = fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), &reserved.id)
        .await
        .unwrap()
        .expect("reservation remains the same deployment");
    assert_eq!(activated.status, "provisioning");
    assert_eq!(
        activated.current_release_id.as_deref(),
        Some(release_id.as_str())
    );
    assert!(activated.stack_state.is_some());
    assert_eq!(
        activated
            .stack_settings
            .expect("activated reservation has stack settings")
            .compute,
        Some(selected_compute),
        "registration must replace reservation placeholders with setup selections"
    );
}

#[tokio::test]
async fn incomplete_setup_handoff_is_rejected_before_deployment_creation() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let mut body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    body.resources
        .retain(|resource| resource.id != "management");

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {json:#}");
    assert!(json.to_string().contains("management"));
}

#[tokio::test]
async fn kubernetes_import_resolves_release_stack_by_runtime_platform() {
    let fixture =
        make_fixture_for_platform(Platform::Kubernetes, Some(stack_with_worker("worker"))).await;
    let body = eks_cluster_import_request("acme-k8s", "us-east-1");

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {:#}", json);

    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();
    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    let stack_state = persisted.stack_state.expect("stack_state must persist");

    assert_eq!(stack_state.platform, Platform::Kubernetes);
    assert!(stack_state.resources.contains_key("default-network"));
    assert!(
        stack_state.resources.contains_key("kubernetes"),
        "Kubernetes substrate should be present in imported stack state"
    );

    let prepared_stack = persisted
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.prepared_stack.as_ref())
        .expect("prepared_stack must be persisted for imported provisioning");
    assert!(
        prepared_stack.resources.contains_key("kubernetes"),
        "prepared stack should be derived with Kubernetes mutations"
    );
}

#[tokio::test]
async fn aws_import_persists_target_environment_info() {
    let fixture = make_fixture(Some(source_stack_without_setup_resources())).await;
    let body = aws_remote_management_import_request(
        "acme-prod",
        "us-west-2",
        "management",
        "210987654321",
    );

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {:#}", json);

    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();
    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");

    assert_eq!(
        persisted.environment_info,
        Some(EnvironmentInfo::Aws(AwsEnvironmentInfo {
            account_id: "210987654321".to_string(),
            region: "us-west-2".to_string(),
        }))
    );
}

#[tokio::test]
async fn aws_cloudformation_import_accepts_stringified_booleans() {
    let fixture = make_fixture(Some(source_stack_without_setup_resources())).await;
    let mut body = aws_remote_management_import_request(
        "acme-prod",
        "us-west-2",
        "management",
        "210987654321",
    );
    body.resources[0].import_data["managementPermissionsApplied"] =
        serde_json::Value::String("true".to_string());

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {:#}", json);
}

#[tokio::test]
async fn gcp_import_persists_target_environment_info() {
    let fixture =
        make_fixture_for_platform(Platform::Gcp, Some(source_stack_without_setup_resources()))
            .await;
    let mut body = gcp_remote_management_import_request(
        "acme-prod",
        "us-central1",
        "management",
        "customer-project",
        Some("123456789012"),
    );

    reserve_gcp_import_fixture(&fixture, &mut body).await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::OK, "body = {:#}", json);

    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();
    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");

    assert_ne!(persisted.status, "initial-setup");
    assert!(!persisted
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .contains_key("enable-cloud-quotas"));
    assert!(!persisted
        .runtime_metadata
        .as_ref()
        .unwrap()
        .prepared_stack
        .as_ref()
        .unwrap()
        .resources
        .contains_key("enable-cloud-quotas"));

    assert_eq!(
        persisted.environment_info,
        Some(EnvironmentInfo::Gcp(GcpEnvironmentInfo {
            project_number: "123456789012".to_string(),
            project_id: "customer-project".to_string(),
            region: "us-central1".to_string(),
        }))
    );
}

#[tokio::test]
async fn gcp_import_retains_delivered_quota_activation() {
    let fixture =
        make_fixture_for_platform(Platform::Gcp, Some(source_stack_without_setup_resources()))
            .await;
    let mut body = gcp_remote_management_import_request(
        "quota-enabled",
        "us-central1",
        "management",
        "example-project",
        Some("123456789012"),
    );
    body.resources.push(ImportedResource {
        id: "enable-cloud-quotas".into(),
        resource_type: alien_core::ServiceActivation::RESOURCE_TYPE,
        import_data: serde_json::json!({
            "projectId": "example-project",
            "serviceName": "cloudquotas.googleapis.com",
            "activated": true
        }),
    });
    reserve_gcp_import_fixture(&fixture, &mut body).await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();
    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        persisted.stack_state.as_ref().unwrap().resources["enable-cloud-quotas"].status,
        ResourceStatus::Running
    );
    assert!(persisted
        .runtime_metadata
        .as_ref()
        .unwrap()
        .prepared_stack
        .as_ref()
        .unwrap()
        .resources
        .contains_key("enable-cloud-quotas"));
}

#[tokio::test]
async fn azure_import_persists_target_environment_info() {
    let fixture = make_fixture_for_platform(
        Platform::Azure,
        Some(source_stack_without_setup_resources()),
    )
    .await;
    let body = azure_remote_management_import_request(
        "acme-prod",
        "eastus",
        "management",
        "00000000-0000-0000-0000-000000000123",
        "00000000-0000-0000-0000-000000000456",
    );

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {:#}", json);

    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();
    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");

    assert_eq!(
        persisted.environment_info,
        Some(EnvironmentInfo::Azure(AzureEnvironmentInfo {
            tenant_id: "00000000-0000-0000-0000-000000000456".to_string(),
            subscription_id: "00000000-0000-0000-0000-000000000123".to_string(),
            location: "eastus".to_string(),
        }))
    );
}

#[tokio::test]
async fn re_import_replaces_stack_state() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");

    let (s1, j1) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(s1, StatusCode::CREATED);
    let first: StackImportResponse = serde_json::from_value(j1).unwrap();

    let imported = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &first.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    fixture
        .deployment_store
        .reconcile(
            &alien_manager::auth::Subject::system(),
            ReconcileData {
                deployment_id: imported.id,
                session: "test-reconcile".to_string(),
                execution_claim: None,
                state: DeploymentState {
                    status: DeploymentStatus::Running,
                    platform: imported.platform,
                    current_release: Some(ReleaseInfo {
                        release_id: fixture.release_id.clone(),
                        version: None,
                        description: None,
                        stack: stack_with_storage("assets"),
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    target_release: None,
                    stack_state: imported.stack_state,
                    error: None,
                    environment_info: imported.environment_info,
                    runtime_metadata: imported.runtime_metadata,
                    retry_requested: false,
                    protocol_version: imported.deployment_protocol_version,
                },
                update_heartbeat: false,
                suggested_delay_ms: None,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
                capabilities: vec![],
                operator_version: None,
                operations_report: None,
            },
        )
        .await
        .expect("deployment should reach a stable state before re-import");

    let mut body = body;
    body.resources[0].import_data = serde_json::to_value(AwsStorageImportData {
        bucket_name: "acme-imports-v2".to_string(),
        bucket_arn: "arn:aws:s3:::acme-imports-v2".to_string(),
    })
    .unwrap();
    let (s2, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(s2, StatusCode::OK, "body = {:#}", json);
    let second: StackImportResponse = serde_json::from_value(json).unwrap();
    assert_eq!(second.deployment_id, first.deployment_id);

    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &first.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    assert_eq!(persisted.status, "update-pending");
    let state = persisted.stack_state.expect("stack state is updated");
    let outputs = state
        .resources
        .get("assets")
        .and_then(|r| r.outputs.as_ref())
        .expect("updated resource has outputs");
    let outputs_json = serde_json::to_value(outputs).unwrap();
    assert!(
        outputs_json.to_string().contains("acme-imports-v2"),
        "updated import data should replace the persisted stack state: {outputs_json:#}"
    );
}

#[tokio::test]
async fn re_import_repairs_terminal_initial_failures() {
    for failed_status in [
        DeploymentStatus::PreflightsFailed,
        DeploymentStatus::InitialSetupFailed,
        DeploymentStatus::ProvisioningFailed,
    ] {
        let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
        let mut body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");

        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
        assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
        let imported: StackImportResponse = serde_json::from_value(json).unwrap();

        let deployment = fixture
            .deployment_store
            .get_deployment(
                &alien_manager::auth::Subject::system(),
                &imported.deployment_id,
            )
            .await
            .unwrap()
            .expect("deployment must persist");
        fixture
            .deployment_store
            .reconcile(
                &alien_manager::auth::Subject::system(),
                ReconcileData {
                    deployment_id: deployment.id,
                    session: "failed-initial-deployment".to_string(),
                    execution_claim: None,
                    state: DeploymentState {
                        status: failed_status,
                        platform: deployment.platform,
                        current_release: Some(ReleaseInfo {
                            release_id: fixture.release_id.clone(),
                            version: None,
                            description: None,
                            stack: stack_with_storage("assets"),
                            signed: None,
                            signer_lists: Vec::new(),
                        }),
                        target_release: None,
                        stack_state: deployment.stack_state,
                        error: None,
                        environment_info: deployment.environment_info,
                        runtime_metadata: deployment.runtime_metadata,
                        retry_requested: false,
                        protocol_version: deployment.deployment_protocol_version,
                    },
                    update_heartbeat: false,
                    suggested_delay_ms: None,
                    heartbeats: vec![],
                    observed_inventory_batches: vec![],
                    capabilities: vec![],
                    operator_version: None,
                    operations_report: None,
                },
            )
            .await
            .expect("fixture should enter a stable failure state");

        body.resources[0].import_data = serde_json::to_value(AwsStorageImportData {
            bucket_name: "acme-imports-repaired".to_string(),
            bucket_arn: "arn:aws:s3:::acme-imports-repaired".to_string(),
        })
        .unwrap();
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "stable failure {failed_status:?} must be repairable: {json:#}"
        );

        let persisted = fixture
            .deployment_store
            .get_deployment(
                &alien_manager::auth::Subject::system(),
                &imported.deployment_id,
            )
            .await
            .unwrap()
            .expect("deployment must persist");
        assert_eq!(persisted.status, "update-pending");
        let outputs = persisted
            .stack_state
            .as_ref()
            .and_then(|state| state.resources.get("assets"))
            .and_then(|resource| resource.outputs.as_ref())
            .expect("repaired setup outputs must persist");
        assert!(serde_json::to_value(outputs)
            .unwrap()
            .to_string()
            .contains("acme-imports-repaired"));
    }
}

#[tokio::test]
async fn re_import_advances_setup_registration_replay_baseline() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let mut first_request =
        aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    first_request.setup_metadata = Some(serde_json::json!({
        "setupRegistrationOperationId": "operation-1",
        "stackName": "customer-stack"
    }));

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &first_request).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let imported: StackImportResponse = serde_json::from_value(json).unwrap();

    let deployment = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &imported.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    fixture
        .deployment_store
        .reconcile(
            &alien_manager::auth::Subject::system(),
            ReconcileData {
                deployment_id: deployment.id,
                session: "test-reconcile".to_string(),
                execution_claim: None,
                state: DeploymentState {
                    status: DeploymentStatus::Running,
                    platform: deployment.platform,
                    current_release: Some(ReleaseInfo {
                        release_id: fixture.release_id.clone(),
                        version: None,
                        description: None,
                        stack: stack_with_storage("assets"),
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    target_release: None,
                    stack_state: deployment.stack_state,
                    error: None,
                    environment_info: deployment.environment_info,
                    runtime_metadata: deployment.runtime_metadata,
                    retry_requested: false,
                    protocol_version: deployment.deployment_protocol_version,
                },
                update_heartbeat: false,
                suggested_delay_ms: None,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
                capabilities: vec![],
                operator_version: None,
                operations_report: None,
            },
        )
        .await
        .expect("deployment should reach running before re-import");

    let mut second_request = first_request;
    second_request.setup_metadata = Some(serde_json::json!({
        "setupRegistrationOperationId": "operation-2"
    }));
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &second_request).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");

    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &imported.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    let setup_metadata = persisted
        .setup_metadata
        .expect("new replay baseline must persist");
    assert_eq!(
        setup_metadata["setupRegistrationOperationId"],
        "operation-2"
    );
    assert!(setup_metadata["setupRegistrationImportHash"].is_string());
    assert_eq!(setup_metadata["stackName"], "customer-stack");

    fixture
        .deployment_store
        .set_redeploy(
            &alien_manager::auth::Subject::system(),
            &imported.deployment_id,
        )
        .await
        .expect("deployment should advance beyond a re-importable state");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &second_request).await;
    assert_eq!(status, StatusCode::OK, "exact retry body = {json:#}");
}

/// A setup source that rolls back to what is installed sends an unchanged
/// import under a new registration operation, often while the deployment is
/// still busy. Refusing it fails the rollback, so it succeeds and writes nothing.
#[tokio::test]
async fn unchanged_import_with_a_new_operation_succeeds_while_reconciling() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let mut request = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    request.setup_metadata = Some(serde_json::json!({
        "setupRegistrationOperationId": "operation-1"
    }));
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &request).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let imported: StackImportResponse = serde_json::from_value(json).unwrap();
    let read = || async {
        fixture
            .deployment_store
            .get_deployment(
                &alien_manager::auth::Subject::system(),
                &imported.deployment_id,
            )
            .await
            .unwrap()
            .expect("deployment must persist")
    };
    let before = read().await;
    assert!(
        !matches!(
            before.status.as_str(),
            "running" | "update-failed" | "provisioning-failed"
        ),
        "the deployment must still be reconciling, got {}",
        before.status
    );

    request.setup_metadata = Some(serde_json::json!({
        "setupRegistrationOperationId": "operation-2"
    }));
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &request).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");

    let after = read().await;
    assert_eq!(after.status, before.status);
    assert_eq!(after.setup_metadata, before.setup_metadata);
    assert_eq!(
        serde_json::to_value(&after.stack_state).unwrap(),
        serde_json::to_value(&before.stack_state).unwrap()
    );
}

#[tokio::test]
async fn explicit_release_id_is_persisted() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let release_id = fixture.release_id.clone().expect("fixture has a release");
    let mut body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    body.release_id = Some(release_id.clone());

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {:#}", json);

    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();
    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    assert_eq!(persisted.desired_release_id, Some(release_id));
}

#[tokio::test]
async fn native_deployment_blocks_imported_name() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    fixture
        .deployment_store
        .create_deployment(
            &alien_manager::auth::Subject::system(),
            CreateDeploymentParams {
                deployment_protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                name: "acme-prod".to_string(),
                deployment_group_id: fixture.deployment_group_id.clone(),
                platform: Platform::Aws,
                base_platform: None,
                stack_settings: StackSettings::default(),
                public_subdomain: None,
                stack_state: None,
                environment_variables: None,
                input_values: Default::default(),
                setup_item: None,
                deployment_token: None,
            },
        )
        .await
        .unwrap();

    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CONFLICT, "body = {:#}", json);
}

#[tokio::test]
async fn different_names_create_independent_deployments() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let body_a = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let body_b = aws_s3_import_request("acme-staging", "us-east-1", "assets", "acme-imports");

    let (sa, ja) = post_import(&fixture, Some(&fixture.dg_token), &body_a).await;
    assert_eq!(sa, StatusCode::CREATED);
    let ra: StackImportResponse = serde_json::from_value(ja).unwrap();

    let (sb, jb) = post_import(&fixture, Some(&fixture.dg_token), &body_b).await;
    assert_eq!(sb, StatusCode::CREATED);
    let rb: StackImportResponse = serde_json::from_value(jb).unwrap();

    assert_ne!(
        ra.deployment_id, rb.deployment_id,
        "different deployment names must produce different deployments"
    );
}

#[tokio::test]
async fn missing_bearer_returns_401() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");

    let (status, _) = post_import(&fixture, None, &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn admin_token_is_rejected_with_403() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");

    let (status, json) = post_import(&fixture, Some(&fixture.admin_token), &body).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "workspace-admin tokens lack the deployment-group-scoped semantic that \
         the import endpoint requires; got body = {:#}",
        json
    );
}

#[tokio::test]
async fn missing_release_returns_400() {
    // No stack seeded -> get_latest_release returns None.
    let fixture = make_fixture(None).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {:#}", json);
}

#[tokio::test]
async fn unknown_resource_id_returns_400() {
    // Stack has `assets`, but the request claims `not-in-stack`.
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "not-in-stack", "acme-imports");

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {:#}", json);
}

#[tokio::test]
async fn empty_resources_returns_400() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let mut body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    body.resources.clear();

    let (status, _) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn missing_deployment_name_returns_400() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let mut body = aws_s3_import_request("", "us-east-1", "assets", "acme-imports");
    body.deployment_name.clear();

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {:#}", json);
}

#[tokio::test]
async fn missing_setup_import_format_version_returns_incompatible_error() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let mut json = serde_json::to_value(body).unwrap();
    json.as_object_mut()
        .expect("stack import request should serialize to object")
        .remove("setupImportFormatVersion");

    let (status, json) = post_import_json(&fixture, Some(&fixture.dg_token), json).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {:#}", json);
    assert_eq!(json["code"], "INCOMPATIBLE_SETUP_IMPORT");
}

#[tokio::test]
async fn malformed_setup_import_format_version_returns_incompatible_error() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let mut json = serde_json::to_value(body).unwrap();
    json["setupImportFormatVersion"] = serde_json::Value::String("1".to_string());

    let (status, json) = post_import_json(&fixture, Some(&fixture.dg_token), json).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {:#}", json);
    assert_eq!(json["code"], "INCOMPATIBLE_SETUP_IMPORT");
}

#[tokio::test]
async fn invalid_resource_prefix_returns_400() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let mut body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    body.resource_prefix = "Acme_Prod".to_string();

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {:#}", json);
}

/// Build a Stack whose second storage is gated on a declared deployer boolean.
/// Two stores behind one gate, as a release with a dependent pair of resources has it.
fn stack_with_two_gated_stores() -> Stack {
    let mut stack = stack_with_gated_storage("assets", "extras");
    let replica = stack_with_gated_storage("assets", "extras-replica")
        .resources
        .remove("extras-replica")
        .unwrap();
    stack
        .resources
        .insert("extras-replica".to_string(), replica);
    stack
}

fn stack_with_gated_storage(ungated_id: &str, gated_id: &str) -> Stack {
    Stack::new("imported".to_string())
        .inputs(vec![alien_core::StackInputDefinition::deployer_boolean(
            "extrasEnabled",
            "Enable extras",
            "Whether to create the extras store.",
            Some(true),
        )])
        .add(
            Storage::new(ungated_id.to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .add_enabled_when(
            Storage::new(gated_id.to_string()).build(),
            ResourceLifecycle::Frozen,
            "extrasEnabled",
        )
        .build()
}

/// A setup import that omitted a gated resource: the stored prepared stack
/// must exclude it, or provisioning would create the very resource the
/// deployer declined.
#[tokio::test]
async fn a_declined_gated_resource_is_stripped_from_the_prepared_stack() {
    let fixture = make_fixture(Some(stack_with_gated_storage("assets", "extras"))).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {:#}", json);
    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();

    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    let prepared_stack = persisted
        .runtime_metadata
        .as_ref()
        .expect("runtime_metadata must be persisted")
        .prepared_stack
        .as_ref()
        .expect("prepared_stack must be persisted for imported provisioning");

    assert!(
        !prepared_stack.resources.contains_key("extras"),
        "the import omitted the gated store, so the prepared stack must not \
         carry it into provisioning"
    );
    assert!(prepared_stack.resources.contains_key("assets"));
    assert_eq!(
        persisted
            .runtime_metadata
            .as_ref()
            .expect("runtime_metadata must be persisted")
            .persisted_gate_answers
            .get("extrasEnabled"),
        Some(&false),
        "the declined answer is recorded at import, where the fixity check \
         holds every later value against it"
    );
}

/// A two-resource variant of `aws_s3_import_request`: the gated store was
/// delivered alongside the ungated one.
fn aws_two_store_import_request(
    deployment_name: &str,
    region: &str,
    ungated_id: &str,
    gated_id: &str,
) -> StackImportRequest {
    let mut request = aws_s3_import_request(deployment_name, region, ungated_id, "acme-imports");
    request.resources.push(ImportedResource {
        id: gated_id.to_string(),
        resource_type: alien_core::Storage::RESOURCE_TYPE.into(),
        import_data: serde_json::to_value(AwsStorageImportData {
            bucket_name: "acme-extras".to_string(),
            bucket_arn: "arn:aws:s3:::acme-extras".to_string(),
        })
        .unwrap(),
    });
    request
}

/// An accepted answer is recorded too, and a re-registration that flips it is
/// refused synchronously — the setup artifact's custom resource fails, which
/// is what forces CloudFormation to roll the parameter edit back.
#[tokio::test]
async fn a_reimport_flipping_a_frozen_gate_answer_is_refused() {
    let fixture = make_fixture(Some(stack_with_gated_storage("assets", "extras"))).await;

    // First install: the deployer accepted the gated store.
    let accepted = aws_two_store_import_request("acme-prod", "us-east-1", "assets", "extras");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &accepted).await;
    assert_eq!(status, StatusCode::CREATED, "body = {:#}", json);
    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();

    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    assert_eq!(
        persisted
            .runtime_metadata
            .as_ref()
            .expect("runtime_metadata must be persisted")
            .persisted_gate_answers
            .get("extrasEnabled"),
        Some(&true),
        "the accepted answer is recorded at import"
    );

    // The deployment must be in a re-importable state before the flipped
    // answer can even reach the fixity check.
    fixture
        .deployment_store
        .reconcile(
            &alien_manager::auth::Subject::system(),
            ReconcileData {
                deployment_id: persisted.id.clone(),
                session: "test-reconcile".to_string(),
                execution_claim: None,
                state: DeploymentState {
                    status: DeploymentStatus::Running,
                    platform: persisted.platform,
                    current_release: Some(ReleaseInfo {
                        release_id: fixture.release_id.clone(),
                        version: None,
                        description: None,
                        stack: stack_with_gated_storage("assets", "extras"),
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    target_release: None,
                    stack_state: persisted.stack_state.clone(),
                    error: None,
                    environment_info: persisted.environment_info.clone(),
                    runtime_metadata: persisted.runtime_metadata.clone(),
                    retry_requested: false,
                    protocol_version: persisted.deployment_protocol_version,
                },
                update_heartbeat: false,
                suggested_delay_ms: None,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
                capabilities: vec![],
                operator_version: None,
                operations_report: None,
            },
        )
        .await
        .expect("deployment should reach a stable state before re-import");

    // The re-registration omits the gated store: a flipped answer.
    let declined = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &declined).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a frozen gate is answered once; body = {json:#}"
    );
    assert_eq!(
        json.get("code").and_then(|code| code.as_str()),
        Some("FROZEN_GATE_ANSWER_CHANGED"),
        "body = {json:#}"
    );
}

/// ALIEN-10941. A setup of another release than the one an installed deployment is set to is
/// refused with the way out, in both directions. The deployment's own setup generated wrongly, a
/// setup of another fingerprint version and a first install keep the advice to generate it again.
/// So does a setup that is checked against the newest release: a pin would change nothing there.
/// Every refusal leaves the deployment as it was.
#[tokio::test]
async fn a_setup_of_another_release_is_refused_with_the_way_out() {
    let fingerprint = |stack: &Stack| {
        alien_cli_common::setup_fingerprint::setup_fingerprint(
            &serde_json::to_value(stack).unwrap(),
            "aws",
        )
        .0
    };
    let small = stack_with_storage("assets");
    let large = stack_with_storage("assets").add_extra_storage("extras");
    let mut small_setup = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    small_setup.setup_fingerprint = fingerprint(&small);
    let mut large_setup =
        aws_two_store_import_request("acme-prod", "us-east-1", "assets", "extras");
    large_setup.setup_fingerprint = fingerprint(&large);
    let missing = "Setup registration is missing setup-owned resources: extras. ";
    let unowned =
        "Setup registration includes resources that setup does not own for manual setup: extras. ";
    let pin = "pin the deployment to the release the setup came with";
    let regenerate = "Regenerate and rerun the setup artifact.";

    for (wanted, own, other, reason) in [
        (&large, &large_setup, &small_setup, missing),
        (&small, &small_setup, &large_setup, unowned),
    ] {
        let fixture = make_fixture(Some(wanted.clone())).await;
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), other).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body = {json:#}");
        assert_eq!(json["message"], format!("{reason}{regenerate}"));

        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), own).await;
        assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
        let deployment_id = serde_json::from_value::<StackImportResponse>(json)
            .unwrap()
            .deployment_id;
        mark_imported_deployment_running(&fixture, &deployment_id, wanted.clone()).await;
        let before = stored(&fixture, &deployment_id).await;

        let mut wrongly_generated = other.clone();
        wrongly_generated.setup_fingerprint = own.setup_fingerprint.clone();
        let mut other_version = other.clone();
        other_version.setup_fingerprint_version += 1;
        for (setup, advice) in [
            (other, pin),
            (&wrongly_generated, regenerate),
            (&other_version, regenerate),
        ] {
            let (status, json) = import_verified(&fixture, &before, setup).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "body = {json:#}");
            let message = json["message"].as_str().expect("error message");
            assert!(message.starts_with(reason), "{message}");
            assert!(message.contains(advice), "{message}");
            assert_eq!(advice == pin, !message.contains(regenerate), "{message}");

            let (status, json) = post_import(&fixture, Some(&fixture.dg_token), setup).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "body = {json:#}");
            assert_eq!(json["message"], format!("{reason}{regenerate}"));
        }
        let after = stored(&fixture, &deployment_id).await;
        assert_eq!(after.current_release_id, before.current_release_id);
        assert_eq!(after.desired_release_id, before.desired_release_id);
        assert_eq!(after.setup_fingerprint, before.setup_fingerprint);
        assert_eq!(after.runtime_metadata, before.runtime_metadata);

        // The deployment's own setup is still accepted.
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), own).await;
        assert_eq!(status, StatusCode::OK, "body = {json:#}");
    }
}

/// Moves an imported deployment to `running` on the seeded release, the state a
/// setup rerun registers against.
async fn mark_imported_deployment_running(fixture: &Fixture, deployment_id: &str, stack: Stack) {
    let imported = fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), deployment_id)
        .await
        .unwrap()
        .expect("deployment must persist");
    fixture
        .deployment_store
        .reconcile(
            &alien_manager::auth::Subject::system(),
            ReconcileData {
                deployment_id: imported.id,
                session: "test-reconcile".to_string(),
                execution_claim: None,
                state: DeploymentState {
                    status: DeploymentStatus::Running,
                    platform: imported.platform,
                    current_release: Some(ReleaseInfo {
                        release_id: fixture.release_id.clone(),
                        version: None,
                        description: None,
                        stack,
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    target_release: None,
                    stack_state: imported.stack_state,
                    error: None,
                    environment_info: imported.environment_info,
                    runtime_metadata: imported.runtime_metadata,
                    retry_requested: false,
                    protocol_version: imported.deployment_protocol_version,
                },
                update_heartbeat: false,
                suggested_delay_ms: None,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
                capabilities: vec![],
                operator_version: None,
                operations_report: None,
            },
        )
        .await
        .expect("deployment should reach a stable state before re-import");
}

/// Heartbeats decide management permission sets (`storage/heartbeat` here), which setup installs
/// and a setup rerun cannot change. The registration must refuse the change itself, so the setup
/// run fails and rolls back, instead of recording a target the update preflight then rejects.
/// A setting that leaves management permissions alone still re-registers.
#[tokio::test]
async fn a_reimport_changing_management_permissions_through_settings_is_refused() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let installed = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    assert_eq!(installed.stack_settings.heartbeats, HeartbeatsMode::On);
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let deployment_id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    mark_imported_deployment_running(&fixture, &deployment_id, stack_with_storage("assets")).await;
    let before = fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), &deployment_id)
        .await
        .unwrap()
        .expect("deployment must persist");
    assert_eq!(before.status, "running");

    let mut heartbeats_off = installed.clone();
    heartbeats_off.stack_settings.heartbeats = HeartbeatsMode::Off;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &heartbeats_off).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {json:#}");
    assert_eq!(json["code"], "BAD_REQUEST", "body = {json:#}");
    let message = json["message"].as_str().expect("error message");
    assert!(
        message.contains("Changing heartbeats after setup")
            && message.contains("Management permissions configuration was modified"),
        "{message}"
    );
    let after_refusal = fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), &deployment_id)
        .await
        .unwrap()
        .expect("deployment must persist");
    assert_eq!(after_refusal.status, "running", "no update was scheduled");
    assert_eq!(
        after_refusal.stack_settings, before.stack_settings,
        "refused settings are not recorded"
    );
    assert_eq!(after_refusal.runtime_metadata, before.runtime_metadata);
    assert_eq!(after_refusal.setup_metadata, before.setup_metadata);

    let mut approval_required = installed.clone();
    approval_required.stack_settings.updates = UpdatesMode::ApprovalRequired;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &approval_required).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let accepted = fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), &deployment_id)
        .await
        .unwrap()
        .expect("deployment must persist");
    let accepted_settings = accepted.stack_settings.expect("stack settings");
    assert_eq!(accepted_settings.updates, UpdatesMode::ApprovalRequired);
    assert_eq!(accepted_settings.heartbeats, HeartbeatsMode::On);
}

/// A CloudFormation stack update that adds a setup-owned resource registers the new setup, and
/// when the update fails, CloudFormation rolls the registration back to the properties it had
/// before and deletes the resources it added. The update's setup was already imported, so the
/// rollback returns to the previous setup and its release even though the apply has not started.
#[tokio::test]
async fn a_rollback_while_the_imported_update_is_pending_returns_to_the_previous_setup() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let installed = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let deployment_id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    mark_imported_deployment_running(&fixture, &deployment_id, stack_with_storage("assets")).await;
    let next_release_id = fixture
        .state
        .release_store
        .create_release(
            &alien_manager::auth::Subject::system(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(
                    Platform::Aws,
                    stack_with_storage("assets").add_extra_storage("extras"),
                )]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap()
        .id;

    // The update registers a setup that also delivers `extras`.
    let mut update = aws_two_store_import_request("acme-prod", "us-east-1", "assets", "extras");
    update.release_id = Some(next_release_id.clone());
    update.setup_fingerprint = "updated".to_string();
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &update).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let pending = fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), &deployment_id)
        .await
        .unwrap()
        .unwrap();
    let authorization = pending
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.setup_update_authorization.clone())
        .expect("the update records its authorization");

    // The update fails and CloudFormation registers the properties it had before, for the same
    // release the deployment now targets.
    let c_release = pending
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.previous_setup.as_ref())
        .and_then(|previous| previous.release_id.clone());
    assert!(
        pending
            .stack_state
            .as_ref()
            .unwrap()
            .resources
            .contains_key("extras"),
        "the update's setup resources were imported"
    );
    let mut rollback = installed.clone();
    rollback.release_id = Some(next_release_id);
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &rollback).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    let metadata = after.runtime_metadata.as_ref().unwrap();
    assert!(metadata.setup_update_authorization.is_none());
    assert!(metadata.pending_prepared_stack.is_none());
    assert!(metadata.previous_setup.as_ref().is_some_and(|p| p.restored));
    assert_eq!(after.current_release_id, c_release);
    assert_eq!(
        after.setup_fingerprint,
        Some(installed.setup_fingerprint.clone())
    );
    assert!(!after.stack_state.unwrap().resources.contains_key("extras"));
}

/// An update that changes only permissions imports no new setup resource, so the stack state
/// cannot show it was imported. Rolling it back still returns to the previous setup and leaves
/// nothing pending.
#[tokio::test]
async fn a_rollback_of_a_permissions_only_update_leaves_nothing_pending() {
    // Management permissions are not part of any setup resource's configuration, so the update
    // leaves the stack state as it was.
    let with_management = || {
        Stack::new("imported".to_string())
            .management(alien_core::ManagementPermissions::Extend(
                PermissionProfile::new().global(["storage/data-read"]),
            ))
            .add(
                Storage::new("assets".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build()
    };
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let installed = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let deployment_id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    mark_imported_deployment_running(&fixture, &deployment_id, stack_with_storage("assets")).await;
    let next_release_id = fixture
        .state
        .release_store
        .create_release(
            &alien_manager::auth::Subject::system(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(Platform::Aws, with_management())]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap()
        .id;

    let mut update = installed.clone();
    update.release_id = Some(next_release_id.clone());
    update.setup_fingerprint = "updated".to_string();
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &update).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let pending = stored(&fixture, &deployment_id).await;
    let metadata = pending.runtime_metadata.as_ref().unwrap();
    assert!(metadata.setup_update_authorization.is_some());
    assert!(
        metadata
            .previous_setup
            .as_ref()
            .is_some_and(|previous| previous.frozen_state_unchanged),
        "the update changed no setup resource's configuration"
    );

    let mut rollback = installed.clone();
    rollback.release_id = Some(next_release_id);
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &rollback).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    let metadata = after.runtime_metadata.as_ref().unwrap();
    assert!(metadata.setup_update_authorization.is_none());
    assert!(metadata.pending_prepared_stack.is_none());
    assert!(metadata.previous_setup.as_ref().is_some_and(|p| p.restored));
    assert_eq!(
        after.setup_fingerprint,
        Some(installed.setup_fingerprint.clone())
    );
}

/// Reports the deployment as the deployment loop would at `status`, running `release_id`, after
/// `edit` changed its runtime metadata.
async fn report_deployment(
    fixture: &Fixture,
    deployment_id: &str,
    status: DeploymentStatus,
    release_id: &str,
    edit: impl FnOnce(&mut alien_core::RuntimeMetadata),
) {
    report_deployment_state(fixture, deployment_id, status, release_id, edit, |_| {}).await
}

/// Like `report_deployment`, also letting `edit_state` change the reported stack state.
async fn report_deployment_state(
    fixture: &Fixture,
    deployment_id: &str,
    status: DeploymentStatus,
    release_id: &str,
    edit: impl FnOnce(&mut alien_core::RuntimeMetadata),
    edit_state: impl FnOnce(&mut Option<StackState>),
) {
    let imported = fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), deployment_id)
        .await
        .unwrap()
        .expect("deployment must persist");
    let mut metadata = imported.runtime_metadata.clone().expect("runtime metadata");
    edit(&mut metadata);
    let mut reported_state = imported.stack_state.clone();
    edit_state(&mut reported_state);
    fixture
        .deployment_store
        .reconcile(
            &alien_manager::auth::Subject::system(),
            ReconcileData {
                deployment_id: imported.id,
                session: "test-reconcile".to_string(),
                execution_claim: None,
                state: DeploymentState {
                    status,
                    platform: imported.platform,
                    current_release: Some(ReleaseInfo {
                        release_id: Some(release_id.to_string()),
                        version: None,
                        description: None,
                        stack: stack_with_storage("assets"),
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    target_release: None,
                    stack_state: reported_state,
                    error: None,
                    environment_info: imported.environment_info,
                    runtime_metadata: Some(metadata),
                    retry_requested: false,
                    protocol_version: imported.deployment_protocol_version,
                },
                update_heartbeat: false,
                suggested_delay_ms: None,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
                capabilities: vec![],
                operator_version: None,
                operations_report: None,
            },
        )
        .await
        .expect("the report is stored");
}

/// Installs setup C (storage `assets`), then registers setup D (adds `extras`) for a newer
/// release. Returns the fixture, the deployment id, C's request and D's request.
async fn install_then_register_update() -> (Fixture, String, StackImportRequest, StackImportRequest)
{
    install_then_register_update_with_inputs(None, HashMap::new()).await
}

/// As `install_then_register_update`, for a stack that declares `inputs` and a group that holds
/// `group_values`.
async fn install_then_register_update_with_inputs(
    inputs: Option<serde_json::Value>,
    group_values: HashMap<String, serde_json::Value>,
) -> (Fixture, String, StackImportRequest, StackImportRequest) {
    install_then_register_update_at_version(inputs, group_values, 1).await
}

/// As `install_then_register_update_with_inputs`, with the update's setup prepared at
/// `update_fingerprint_version`.
async fn install_then_register_update_at_version(
    inputs: Option<serde_json::Value>,
    group_values: HashMap<String, serde_json::Value>,
    update_fingerprint_version: u32,
) -> (Fixture, String, StackImportRequest, StackImportRequest) {
    let with_inputs = |mut stack: Stack| {
        if let Some(inputs) = &inputs {
            stack.inputs = serde_json::from_value(inputs.clone()).unwrap();
        }
        stack
    };
    let fixture = make_fixture_with_group_inputs(
        Platform::Aws,
        Some(with_inputs(stack_with_storage("assets"))),
        group_values,
    )
    .await;
    let installed = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let deployment_id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    mark_imported_deployment_running(
        &fixture,
        &deployment_id,
        with_inputs(stack_with_storage("assets")),
    )
    .await;
    let next_release_id = fixture
        .state
        .release_store
        .create_release(
            &alien_manager::auth::Subject::system(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(
                    Platform::Aws,
                    with_inputs(stack_with_storage("assets").add_extra_storage("extras")),
                )]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap()
        .id;
    let mut update = aws_two_store_import_request("acme-prod", "us-east-1", "assets", "extras");
    update.release_id = Some(next_release_id);
    update.setup_fingerprint = "updated".to_string();
    update.setup_fingerprint_version = update_fingerprint_version;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &update).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    (fixture, deployment_id, installed, update)
}

async fn stored(fixture: &Fixture, deployment_id: &str) -> alien_manager::traits::DeploymentRecord {
    fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), deployment_id)
        .await
        .unwrap()
        .unwrap()
}

/// The update's setup was imported and applied, then the update's rollout failed and the
/// deployment adopted the applied setup as its baseline. CloudFormation then cancels the stack
/// update and registers the installed setup again: that is the rollback to the setup before the
/// update. It is accepted through the recorded previous setup, not merged into the adopted state.
#[tokio::test]
async fn a_rollback_after_a_failed_rollout_that_adopted_the_update_returns_to_the_previous_setup() {
    let (fixture, deployment_id, installed, update) = install_then_register_update().await;
    let previous = stored(&fixture, &deployment_id)
        .await
        .runtime_metadata
        .and_then(|metadata| metadata.previous_setup)
        .expect("the update records the setup before it");
    let c_prepared = previous.prepared_stack.clone();
    let update_release = update.release_id.clone().unwrap();
    let d_prepared = stack_with_storage("assets").add_extra_storage("extras");

    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::UpdateFailed,
        fixture.release_id.as_deref().unwrap(),
        |metadata| {
            metadata.pending_prepared_stack = Some(d_prepared.clone());
            metadata.pending_prepared_release_id = Some(update_release.clone());
            alien_deployment::adopt_applied_setup(metadata);
        },
    )
    .await;
    let failed = stored(&fixture, &deployment_id).await;
    let failed_metadata = failed.runtime_metadata.as_ref().unwrap();
    assert!(failed_metadata.setup_update_authorization.is_none());
    assert!(
        failed_metadata.previous_setup.is_some(),
        "adopting the applied setup keeps the way back"
    );

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(
        after.current_release_id.as_deref(),
        fixture.release_id.as_deref()
    );
    let metadata = after.runtime_metadata.as_ref().unwrap();
    assert!(metadata.previous_setup.as_ref().is_some_and(|p| p.restored));
    assert_eq!(metadata.prepared_stack.as_ref(), Some(&c_prepared));
    assert!(metadata.setup_update_authorization.is_none());
    assert!(!after
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .contains_key("extras"));
}

/// D's setup was imported and applied (the deployment runs D), then a later resource of the same
/// stack update fails and CloudFormation registers C's setup again. The deployment returns to
/// C's setup and release, and D's own artifact registered again is still a no-op.
#[tokio::test]
async fn a_rollback_after_the_update_was_applied_returns_to_the_previous_setup() {
    let (fixture, deployment_id, installed, update) = install_then_register_update().await;
    let after_import = stored(&fixture, &deployment_id).await;
    let previous = after_import
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.previous_setup.clone())
        .expect("the update records the setup before it");
    let c_prepared = previous.prepared_stack.clone();
    let update_release = update.release_id.clone().unwrap();

    // The deployment applied D: it runs D's release, with D's prepared stack and no pending grant.
    let d_prepared = stack_with_storage("assets").add_extra_storage("extras");
    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Running,
        &update_release,
        |metadata| {
            metadata.setup_update_authorization = None;
            metadata.prepared_stack = Some(d_prepared.clone());
        },
    )
    .await;
    let applied = stored(&fixture, &deployment_id).await;
    assert_eq!(applied.status, "running");
    assert_eq!(
        applied.current_release_id.as_deref(),
        Some(update_release.as_str())
    );
    assert!(applied
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .contains_key("extras"));

    // D's own artifact registered again changes nothing and keeps the way back.
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &update).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    assert!(stored(&fixture, &deployment_id)
        .await
        .runtime_metadata
        .unwrap()
        .previous_setup
        .is_some());

    // CloudFormation rolls back: C's properties are registered again.
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(
        after.current_release_id.as_deref(),
        fixture.release_id.as_deref()
    );
    assert_eq!(
        after.setup_fingerprint,
        applied_setup_fingerprint(&installed)
    );
    assert_eq!(
        after.status, "update-pending",
        "the deployment deploys C again"
    );
    let metadata = after.runtime_metadata.as_ref().unwrap();
    assert_eq!(metadata.prepared_stack.as_ref(), Some(&c_prepared));
    assert!(metadata.previous_setup.as_ref().is_some_and(|p| p.restored));
    assert!(metadata.setup_update_authorization.is_none());
    let resources = &after.stack_state.as_ref().unwrap().resources;
    assert!(resources.contains_key("assets"));
    assert!(
        !resources.contains_key("extras"),
        "D's frozen resource is no longer tracked"
    );
}

/// C is installed, D's setup is registered and the deployment on it is `status` (not begun when
/// `UpdatePending`), and `next` is released and waits. Returns the fixture, the deployment id, C's request and `next`'s release.
async fn first_setup_while_a_release_waits(
    next: Stack,
    status: DeploymentStatus,
) -> (Fixture, String, StackImportRequest, String) {
    let (fixture, deployment_id, mut installed, update) = install_then_register_update().await;
    let (fingerprint, _) = alien_cli_common::setup_fingerprint::setup_fingerprint(
        &serde_json::to_value(stack_with_storage("assets")).unwrap(),
        "aws",
    );
    installed.setup_fingerprint = fingerprint.clone();
    report_deployment(
        &fixture,
        &deployment_id,
        status,
        update.release_id.as_deref().unwrap(),
        |metadata| {
            if status != DeploymentStatus::UpdatePending {
                metadata.setup_update_authorization = None;
                metadata.prepared_stack =
                    Some(stack_with_storage("assets").add_extra_storage("extras"));
            }
            metadata.previous_setup.as_mut().unwrap().setup_fingerprint = fingerprint;
        },
    )
    .await;
    let next_release_id = fixture
        .state
        .release_store
        .create_release(
            &alien_manager::auth::Subject::system(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(Platform::Aws, next)]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap()
        .id;
    fixture
        .deployment_store
        .set_deployment_desired_release(
            &alien_manager::auth::Subject::system(),
            &deployment_id,
            &next_release_id,
        )
        .await
        .expect("the release waits");
    (fixture, deployment_id, installed, next_release_id)
}

/// `first_setup_while_a_release_waits` with D's setup applied. C's setup registers again within
/// the rollback window, for `next`. Returns the deployment before and after, C's release and
/// `next`'s.
async fn register_the_first_setup_while_a_release_waits(
    next: Stack,
) -> (DeploymentRecord, DeploymentRecord, String, String) {
    let (fixture, deployment_id, mut installed, next_release_id) =
        first_setup_while_a_release_waits(next, DeploymentStatus::Running).await;
    installed.release_id = Some(next_release_id.clone());
    let before = stored(&fixture, &deployment_id).await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    (before, after, fixture.release_id.unwrap(), next_release_id)
}

/// ALIEN-9805. A release that takes out what the last one added has the setup from before it.
/// Registering it within the rollback window installs that release, not the older one.
#[tokio::test]
async fn a_waiting_release_with_the_setup_before_the_last_update_is_not_a_rollback() {
    let (before, after, _, next_release) =
        register_the_first_setup_while_a_release_waits(stack_with_storage("assets")).await;
    let metadata = after.runtime_metadata.as_ref().unwrap();
    let authorization = metadata
        .setup_update_authorization
        .as_ref()
        .expect("the waiting release's setup is authorized");
    assert_eq!(authorization.release_id, next_release);
    let previous = metadata.previous_setup.as_ref().expect("one step back");
    assert!(!previous.restored, "taken as a rollback");
    assert_eq!(previous.update_release_id, next_release);
    assert_eq!(
        previous.restore_release_id(),
        before.current_release_id.as_deref()
    );
}

/// C is installed, D's setup is applied, and C is the wanted release again. Its setup registers
/// from `source`. Returns the fixture, the deployment id, D's request and C's release.
async fn return_to_the_first_release(
    source: ImportSourceKind,
) -> (Fixture, String, StackImportRequest, String) {
    let (fixture, deployment_id, mut installed, mut update) = install_then_register_update().await;
    let first_release = fixture.release_id.clone().unwrap();
    let update_release = update.release_id.clone().unwrap();
    (installed.setup_fingerprint, _) = alien_cli_common::setup_fingerprint::setup_fingerprint(
        &serde_json::to_value(stack_with_storage("assets")).unwrap(),
        "aws",
    );
    installed.release_id = Some(first_release.clone());
    installed.source_kind = Some(source);
    update.source_kind = Some(source);
    // What the manager prepares for D's setup, read from a deployment that installs it fresh.
    let mut fresh = aws_two_store_import_request("acme-fresh", "us-east-1", "assets", "extras");
    fresh.release_id = Some(update_release.clone());
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &fresh).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let fresh_id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    let prepared_update = stored(&fixture, &fresh_id)
        .await
        .runtime_metadata
        .and_then(|metadata| metadata.prepared_stack)
        .expect("a fresh import records its prepared stack");
    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Running,
        &update_release,
        |metadata| {
            metadata.setup_update_authorization = None;
            metadata.prepared_stack = Some(prepared_update);
            metadata.previous_setup.as_mut().unwrap().setup_fingerprint =
                installed.setup_fingerprint.clone();
        },
    )
    .await;
    fixture
        .deployment_store
        .set_deployment_desired_release(
            &alien_manager::auth::Subject::system(),
            &deployment_id,
            &first_release,
        )
        .await
        .expect("the first release is wanted again");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    (fixture, deployment_id, update, first_release)
}

/// ALIEN-11663. A CloudFormation stack updated to the release from before the last update is an
/// update of its own: when it fails, the stack's rollback returns to the release it replaced.
#[tokio::test]
async fn a_cloudformation_update_to_the_release_before_the_last_one_can_be_rolled_back() {
    let (fixture, deployment_id, update, first_release) =
        return_to_the_first_release(ImportSourceKind::CloudFormation).await;
    let update_release = update.release_id.clone().unwrap();

    let metadata = stored(&fixture, &deployment_id)
        .await
        .runtime_metadata
        .unwrap();
    assert_eq!(
        metadata
            .setup_update_authorization
            .expect("the older release's setup is authorized as an update")
            .release_id,
        first_release
    );
    let previous = metadata.previous_setup.expect("one step back");
    assert!(!previous.restored, "taken as a rollback");
    assert_eq!(previous.update_release_id, first_release);
    assert_eq!(previous.restore_release_id(), Some(update_release.as_str()));

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &update).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(
        after.current_release_id.as_deref(),
        Some(update_release.as_str())
    );
    assert!(after
        .runtime_metadata
        .unwrap()
        .previous_setup
        .is_some_and(|previous| previous.restored));
}

/// Terraform goes back by pinning the older release and applying again: a rollback, as before.
#[tokio::test]
async fn a_terraform_apply_of_the_release_before_the_last_one_is_a_rollback() {
    let (fixture, deployment_id, _, first_release) =
        return_to_the_first_release(ImportSourceKind::Terraform).await;
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(
        after.current_release_id.as_deref(),
        Some(first_release.as_str())
    );
    let metadata = after.runtime_metadata.unwrap();
    assert!(metadata.setup_update_authorization.is_none());
    assert!(metadata.previous_setup.is_some_and(|p| p.restored));
}

/// A stack that rolls back while a release with another setup waits still returns to the setup
/// and release from before the update.
#[tokio::test]
async fn a_rollback_while_a_release_with_another_setup_waits_returns_to_the_previous_setup() {
    let (_, after, first_release, _) = register_the_first_setup_while_a_release_waits(
        stack_with_storage("assets").add_extra_storage("reports"),
    )
    .await;
    assert_eq!(
        after.current_release_id.as_deref(),
        Some(first_release.as_str())
    );
    let metadata = after.runtime_metadata.as_ref().unwrap();
    assert!(metadata.previous_setup.as_ref().is_some_and(|p| p.restored));
}

fn applied_setup_fingerprint(request: &StackImportRequest) -> Option<String> {
    Some(request.setup_fingerprint.clone())
}

/// While the deployment is still running the update (its apply is in flight), the rollback cannot
/// be written under the running step: it is refused with a retryable 503 and nothing changes. Once the
/// step finished, the same registration returns to the previous setup.
#[tokio::test]
async fn a_rollback_while_the_update_is_applying_waits_for_the_step() {
    let (fixture, deployment_id, installed, update) = install_then_register_update().await;
    let update_release = update.release_id.clone().unwrap();
    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Updating,
        &update_release,
        |metadata| metadata.setup_update_authorization = None,
    )
    .await;
    let before = stored(&fixture, &deployment_id).await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    // A 5xx: the control plane retries those until CloudFormation's deadline, and fails the
    // registration for good on a 4xx.
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body = {json:#}");
    assert_eq!(json["code"], "IMPORTED_DEPLOYMENT_BUSY");
    assert_eq!(json["retryable"], true);
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(after.runtime_metadata, before.runtime_metadata);
    assert_eq!(after.current_release_id, before.current_release_id);

    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Running,
        &update_release,
        |_| {},
    )
    .await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(
        after.current_release_id.as_deref(),
        fixture.release_id.as_deref()
    );
    assert!(!after.stack_state.unwrap().resources.contains_key("extras"));
}

/// The same while a release with the first setup waits. CloudFormation's registration names no
/// release, so it can be that release's or the rollback: either waits for the step. After it, the
/// waiting release is installed, which has the setup the stack returned to.
#[tokio::test]
async fn a_rollback_while_the_update_is_applying_waits_also_when_a_release_has_that_setup() {
    let (fixture, deployment_id, installed, next_release) =
        first_setup_while_a_release_waits(stack_with_storage("assets"), DeploymentStatus::Updating)
            .await;
    assert_eq!(installed.release_id, None);
    let before = stored(&fixture, &deployment_id).await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body = {json:#}");
    assert_eq!(json["code"], "IMPORTED_DEPLOYMENT_BUSY");
    assert_eq!(json["retryable"], true);
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(after.runtime_metadata, before.runtime_metadata);
    assert_eq!(after.desired_release_id, before.desired_release_id);

    let running = before.current_release_id.unwrap();
    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Running,
        &running,
        |_| {},
    )
    .await;
    assert_eq!(
        stored(&fixture, &deployment_id).await.status,
        "update-pending"
    );
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(after.current_release_id.as_ref(), Some(&next_release));
    let metadata = after.runtime_metadata.unwrap();
    assert_eq!(
        metadata.setup_update_authorization.unwrap().release_id,
        next_release
    );
}

/// Only the update and provisioning states wait: a deployment being deleted keeps the immediate
/// refusal, which the control plane does not retry.
#[tokio::test]
async fn a_rollback_while_the_deployment_is_deleting_is_refused_at_once() {
    let (fixture, deployment_id, installed, update) = install_then_register_update().await;
    let update_release = update.release_id.clone().unwrap();
    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Deleting,
        &update_release,
        |metadata| metadata.setup_update_authorization = None,
    )
    .await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::CONFLICT, "body = {json:#}");
}

/// The deployment moved on past the update (a later release runs, no update is pending), so the
/// setup it replaced is no valid rollback: refused with a 409 that names the recovery, and nothing
/// changes.
#[tokio::test]
async fn the_replaced_setup_registered_after_the_deployment_moved_on_is_refused_with_the_recovery()
{
    let (fixture, deployment_id, installed, _update) = install_then_register_update().await;
    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Running,
        "a-later-live-only-release",
        |metadata| metadata.setup_update_authorization = None,
    )
    .await;
    let before = stored(&fixture, &deployment_id).await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::CONFLICT, "body = {json:#}");
    let message = json["message"].as_str().expect("error message");
    assert!(
        message.contains("has replaced") && message.contains("registration skipped"),
        "{message}"
    );
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(after.current_release_id, before.current_release_id);
    assert_eq!(after.setup_fingerprint, before.setup_fingerprint);
    assert_eq!(after.runtime_metadata, before.runtime_metadata);

    // A Terraform registration gets the Terraform recovery.
    let mut terraform = installed.clone();
    terraform.source_kind = Some(ImportSourceKind::Terraform);
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &terraform).await;
    assert_eq!(status, StatusCode::CONFLICT, "body = {json:#}");
    let message = json["message"].as_str().expect("error message");
    assert!(message.contains("Terraform apply again"), "{message}");
}

/// A deployment that moved on to a later release is not rolled back past the code it runs, and
/// a corrected update imports normally and becomes the new step.
#[tokio::test]
async fn a_rollback_after_a_later_release_is_not_accepted_and_a_corrected_update_imports() {
    let (fixture, deployment_id, installed, update) = install_then_register_update().await;
    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Running,
        "a-later-live-only-release",
        |metadata| metadata.setup_update_authorization = None,
    )
    .await;
    let before = stored(&fixture, &deployment_id).await;
    let (status, _) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_ne!(
        status,
        StatusCode::OK,
        "a rollback must not downgrade past a later release"
    );
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(after.current_release_id, before.current_release_id);
    assert_eq!(after.runtime_metadata, before.runtime_metadata);

    // A corrected update is a different artifact: it is imported, not a rollback.
    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Running,
        update.release_id.as_deref().unwrap(),
        |_| {},
    )
    .await;
    let mut corrected = update.clone();
    corrected.setup_fingerprint = "corrected".to_string();
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &corrected).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let metadata = stored(&fixture, &deployment_id)
        .await
        .runtime_metadata
        .unwrap();
    assert_eq!(
        metadata
            .previous_setup
            .map(|previous| previous.update_setup_fingerprint),
        Some("corrected".to_string())
    );
}

/// Release D's setup update was registered and applied, then D's rollout failed. The installed
/// setup is D's, so registering it again needs no authorization, and the next setup update is
/// compared with D's setup, not with the setup before D.
#[tokio::test]
async fn a_setup_update_after_a_failed_rollout_is_compared_with_the_applied_setup() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let installed = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let deployment_id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    mark_imported_deployment_running(&fixture, &deployment_id, stack_with_storage("assets")).await;

    let release_with = |stack: Stack| {
        let fixture = &fixture;
        async move {
            fixture
                .state
                .release_store
                .create_release(
                    &alien_manager::auth::Subject::system(),
                    CreateReleaseParams {
                        project_id: "default".to_string(),
                        stacks: HashMap::from([(Platform::Aws, stack)]),
                        git_commit_sha: None,
                        git_commit_ref: None,
                        git_commit_message: None,
                        signed_stacks: Default::default(),
                        setup_templates: Default::default(),
                    },
                )
                .await
                .unwrap()
                .id
        }
    };
    let stack_d = stack_with_storage("assets").add_extra_storage("extras");
    let release_d = release_with(stack_d.clone()).await;
    let stack_e = stack_d.clone().add_extra_storage("archive");
    let release_e = release_with(stack_e).await;

    let mut update_d = aws_two_store_import_request("acme-prod", "us-east-1", "assets", "extras");
    update_d.release_id = Some(release_d.clone());
    update_d.setup_fingerprint = "setup-d".to_string();
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &update_d).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let store = &fixture.deployment_store;
    let system = alien_manager::auth::Subject::system();
    let pending = store
        .get_deployment(&system, &deployment_id)
        .await
        .unwrap()
        .unwrap();
    assert!(pending
        .runtime_metadata
        .as_ref()
        .is_some_and(|metadata| metadata.setup_update_authorization.is_some()));

    // What the manager prepares for D's setup, read from a deployment that installs it fresh.
    let mut fresh = aws_two_store_import_request("acme-fresh", "us-east-1", "assets", "extras");
    fresh.release_id = Some(release_d.clone());
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &fresh).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let fresh_id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    let prepared_d = store
        .get_deployment(&system, &fresh_id)
        .await
        .unwrap()
        .and_then(|record| record.runtime_metadata)
        .and_then(|metadata| metadata.prepared_stack)
        .expect("a fresh import records its prepared stack");
    assert_eq!(
        pending
            .runtime_metadata
            .as_ref()
            .and_then(|metadata| metadata.setup_update_authorization.as_ref())
            .map(|authorization| authorization.target_frozen_digest.clone()),
        Some(prepared_d.setup_update_digest())
    );
    // The update runs: the deployment prepares D, and D's rollout fails.
    let mut metadata = pending.runtime_metadata.clone().unwrap();
    metadata.pending_prepared_stack = Some(prepared_d.clone());
    metadata.pending_prepared_release_id = Some(release_d.clone());
    alien_deployment::adopt_applied_setup(&mut metadata);
    assert!(metadata.setup_update_authorization.is_none());
    let (store_ref, system_ref, fixture_ref) = (&store, &system, &fixture);
    let (release_d_ref, stack_d_ref) = (&release_d, &stack_d);
    let fail_rollout = |record: DeploymentRecord, metadata: RuntimeMetadata| async move {
        store_ref
            .reconcile(
                system_ref,
                ReconcileData {
                    deployment_id: record.id.clone(),
                    session: "test-failed-rollout".to_string(),
                    execution_claim: None,
                    state: DeploymentState {
                        status: DeploymentStatus::UpdateFailed,
                        platform: record.platform,
                        current_release: Some(ReleaseInfo {
                            release_id: fixture_ref.release_id.clone(),
                            version: None,
                            description: None,
                            stack: stack_with_storage("assets"),
                            signed: None,
                            signer_lists: Vec::new(),
                        }),
                        target_release: Some(ReleaseInfo {
                            release_id: Some(release_d_ref.clone()),
                            version: None,
                            description: None,
                            stack: stack_d_ref.clone(),
                            signed: None,
                            signer_lists: Vec::new(),
                        }),
                        stack_state: record.stack_state.clone(),
                        error: None,
                        environment_info: record.environment_info.clone(),
                        runtime_metadata: Some(metadata),
                        retry_requested: false,
                        protocol_version: record.deployment_protocol_version,
                    },
                    update_heartbeat: false,
                    suggested_delay_ms: None,
                    heartbeats: vec![],
                    observed_inventory_batches: vec![],
                    capabilities: vec![],
                    operator_version: None,
                    operations_report: None,
                },
            )
            .await
            .expect("the failed rollout is recorded");
    };
    fail_rollout(pending.clone(), metadata).await;

    // D's setup registered again needs no authorization: it is installed.
    update_d.setup_fingerprint = "setup-d-again".to_string();
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &update_d).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let again = store
        .get_deployment(&system, &deployment_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        again
            .runtime_metadata
            .as_ref()
            .and_then(|metadata| metadata.setup_update_authorization.as_ref())
            .is_none(),
        "D's setup is the installed baseline"
    );

    // Setup registered it again, and the deployment prepares D again and fails again.
    let again_metadata = again.runtime_metadata.clone().unwrap();
    fail_rollout(again, again_metadata).await;
    // The next release adds one frozen resource: the authorization covers D to E only.
    let mut update_e = aws_two_store_import_request("acme-prod", "us-east-1", "assets", "extras");
    update_e.resources.push(ImportedResource {
        id: "archive".to_string(),
        resource_type: alien_core::Storage::RESOURCE_TYPE.into(),
        import_data: serde_json::to_value(AwsStorageImportData {
            bucket_name: "acme-archive".to_string(),
            bucket_arn: "arn:aws:s3:::acme-archive".to_string(),
        })
        .unwrap(),
    });
    update_e.release_id = Some(release_e);
    update_e.setup_fingerprint = "setup-e".to_string();
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &update_e).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = store
        .get_deployment(&system, &deployment_id)
        .await
        .unwrap()
        .unwrap();
    let authorization = after
        .runtime_metadata
        .and_then(|metadata| metadata.setup_update_authorization)
        .expect("E changes setup");
    assert_eq!(
        authorization.baseline_frozen_digest,
        prepared_d.setup_update_digest(),
        "E is compared with D's setup"
    );
}

/// The update adds a resource behind a gate the installed setup already answered. The rollback
/// delivers only the installed resources, which contradicts the target release's shared gate if it
/// were resolved first; it is still accepted, or CloudFormation ends in UPDATE_ROLLBACK_FAILED.
#[tokio::test]
async fn a_rollback_is_accepted_when_the_update_added_a_resource_behind_an_answered_gate() {
    let installed_stack = stack_with_gated_storage("assets", "extras");
    let fixture = make_fixture(Some(installed_stack.clone())).await;
    let installed = aws_two_store_import_request("acme-prod", "us-east-1", "assets", "extras");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let deployment_id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    mark_imported_deployment_running(&fixture, &deployment_id, installed_stack).await;

    let next_release_id = fixture
        .state
        .release_store
        .create_release(
            &alien_manager::auth::Subject::system(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(Platform::Aws, stack_with_two_gated_stores())]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap()
        .id;

    let mut update = installed.clone();
    update.release_id = Some(next_release_id.clone());
    update.setup_fingerprint = "updated".to_string();
    update.resources.push(ImportedResource {
        id: "extras-replica".to_string(),
        resource_type: alien_core::Storage::RESOURCE_TYPE.into(),
        import_data: serde_json::to_value(AwsStorageImportData {
            bucket_name: "acme-extras-replica".to_string(),
            bucket_arn: "arn:aws:s3:::acme-extras-replica".to_string(),
        })
        .unwrap(),
    });
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &update).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");

    let mut rollback = installed.clone();
    rollback.release_id = Some(next_release_id);
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &rollback).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
}

/// C declined a gated resource and D enabled it. Rolling D back returns the recorded gate answer
/// and the input values together, or the next reconcile would hold C's stack against D's values.
#[tokio::test]
async fn a_rollback_returns_the_input_values_with_the_gate_answers() {
    let mut gated = stack_with_gated_storage("assets", "extras");
    gated
        .inputs
        .extend(stack_with_storage_and_generated_secret("assets").inputs);
    let fixture = make_fixture(Some(gated.clone())).await;
    let mut installed = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    installed.input_values =
        HashMap::from([("extrasEnabled".to_string(), serde_json::json!(false))]);
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let deployment_id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    let declined = stored(&fixture, &deployment_id).await;
    let c_prepared = declined
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.prepared_stack.clone())
        .unwrap();
    mark_imported_deployment_running(&fixture, &deployment_id, c_prepared).await;
    let declined = stored(&fixture, &deployment_id).await;
    let c_inputs = declined.input_values.clone();
    assert_eq!(
        c_inputs.get("extrasEnabled"),
        Some(&serde_json::json!(false))
    );

    let next_release_id = fixture
        .state
        .release_store
        .create_release(
            &alien_manager::auth::Subject::system(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(Platform::Aws, gated)]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap()
        .id;
    let mut update = aws_two_store_import_request("acme-prod", "us-east-1", "assets", "extras");
    update.release_id = Some(next_release_id);
    update.setup_fingerprint = "updated".to_string();
    update.input_values = HashMap::from([("extrasEnabled".to_string(), serde_json::json!(true))]);
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &update).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let enabled = stored(&fixture, &deployment_id).await;
    assert_eq!(
        enabled.input_values.get("extrasEnabled"),
        Some(&serde_json::json!(true)),
        "the update enabled the gate"
    );

    // A value of the wrong type is refused like a normal import would, and nothing changes.
    let mut invalid = installed.clone();
    invalid.input_values = HashMap::from([("extrasEnabled".to_string(), serde_json::json!("yes"))]);
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &invalid).await;
    assert!(
        status.is_client_error(),
        "status = {status}, body = {json:#}"
    );
    assert_eq!(
        stored(&fixture, &deployment_id).await.input_values,
        enabled.input_values
    );
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(after.input_values, c_inputs);
    // The previous setup keeps no input values, so a generated secret is never copied into the
    // metadata the deployment responses return.
    let secret = after.input_values["databasePassword"].as_str().unwrap();
    assert_eq!(secret.len(), 48);
    assert!(
        !serde_json::to_string(&enabled.runtime_metadata)
            .unwrap()
            .contains(secret),
        "the previous setup record must not hold the generated secret"
    );
    assert_eq!(
        after
            .runtime_metadata
            .as_ref()
            .unwrap()
            .persisted_gate_answers
            .get("extrasEnabled"),
        Some(&false)
    );
}

/// A CloudFormation create-new network registration: the stack names its VPC and
/// subnets but never their availability zones, which the controller discovers.
fn aws_create_new_network_import_request(
    public_subnet_ids: [&str; 2],
    private_subnet_ids: [&str; 2],
) -> StackImportRequest {
    let mut request = aws_s3_import_request("acme-prod", "eu-west-1", "assets", "acme-imports");
    request.stack_settings.network = Some(NetworkSettings::Create {
        cidr: None,
        availability_zones: 2,
    });
    request.resources.push(ImportedResource {
        id: "default-network".to_string(),
        resource_type: Network::RESOURCE_TYPE.into(),
        import_data: serde_json::to_value(AwsNetworkImportData {
            vpc_id: Some("vpc-0123456789abcdef0".to_string()),
            cidr_block: Some("10.42.0.0/16".to_string()),
            internet_gateway_id: Some("igw-0123456789abcdef0".to_string()),
            nat_gateway_id: Some("nat-0123456789abcdef0".to_string()),
            eip_allocation_id: Some("eipalloc-0123456789abcdef0".to_string()),
            egress_public_ips: Vec::new(),
            sandbox_network: None,
            public_subnet_ids: public_subnet_ids.map(str::to_string).to_vec(),
            private_subnet_ids: private_subnet_ids.map(str::to_string).to_vec(),
            public_route_table_id: Some("rtb-public".to_string()),
            private_route_table_id: Some("rtb-private".to_string()),
            security_group_id: Some("sg-0123456789abcdef0".to_string()),
            availability_zones: vec!["eu-west-1a".to_string(), "eu-west-1b".to_string()],
            subnets_by_failure_domain: Default::default(),
            is_byo_vpc: false,
        })
        .unwrap(),
    });
    request
}

/// The subnet-to-zone map the network controller's discovery step records for
/// `aws_create_new_network_import_request(["subnet-pub-a", "subnet-pub-b"], ...)`.
fn discovered_failure_domains() -> serde_json::Value {
    serde_json::json!({
        "eu-west-1a": {
            "publicSubnetIds": ["subnet-pub-a"],
            "privateSubnetIds": ["subnet-priv-a"]
        },
        "eu-west-1b": {
            "publicSubnetIds": ["subnet-pub-b"],
            "privateSubnetIds": ["subnet-priv-b"]
        }
    })
}

/// Imports a create-new network, then records what the network controller's
/// discovery step writes (Ready, with the subnet-to-zone map) and marks the
/// deployment running: the state a CloudFormation stack update registers against.
async fn import_create_new_network_and_discover(fixture: &Fixture) -> String {
    let body = aws_create_new_network_import_request(
        ["subnet-pub-a", "subnet-pub-b"],
        ["subnet-priv-a", "subnet-priv-b"],
    );
    let (status, json) = post_import(fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let deployment_id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;

    let mut deployment = fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), &deployment_id)
        .await
        .unwrap()
        .expect("deployment must persist");
    let mut stack_state = deployment.stack_state.take().expect("imported stack state");
    let network = stack_state
        .resources
        .get_mut("default-network")
        .expect("network is imported");
    assert_eq!(network.status, ResourceStatus::Provisioning);
    let internal = network.internal_state.as_mut().expect("network controller");
    assert_eq!(internal["state"], "discoveringSubnetFailureDomains");
    internal["state"] = serde_json::json!("ready");
    internal["subnetsByFailureDomain"] = discovered_failure_domains();
    network.status = ResourceStatus::Running;

    fixture
        .deployment_store
        .reconcile(
            &alien_manager::auth::Subject::system(),
            ReconcileData {
                deployment_id: deployment.id.clone(),
                session: "network-discovered".to_string(),
                execution_claim: None,
                state: DeploymentState {
                    status: DeploymentStatus::Running,
                    platform: deployment.platform,
                    current_release: Some(ReleaseInfo {
                        release_id: fixture.release_id.clone(),
                        version: None,
                        description: None,
                        stack: stack_with_storage("assets"),
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    target_release: None,
                    stack_state: Some(stack_state),
                    error: None,
                    environment_info: deployment.environment_info,
                    runtime_metadata: deployment.runtime_metadata,
                    retry_requested: false,
                    protocol_version: deployment.deployment_protocol_version,
                },
                update_heartbeat: false,
                suggested_delay_ms: None,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
                capabilities: vec![],
                operator_version: None,
                operations_report: None,
            },
        )
        .await
        .expect("deployment should reach a stable state before re-import");
    deployment_id
}

async fn persisted_network(
    fixture: &Fixture,
    deployment_id: &str,
) -> (String, alien_core::StackResourceState) {
    let deployment = fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), deployment_id)
        .await
        .unwrap()
        .expect("deployment must persist");
    let network = deployment
        .stack_state
        .expect("stack state")
        .resources
        .remove("default-network")
        .expect("network state");
    (deployment.status, network)
}

/// A CloudFormation stack update re-registers the setup (here: only the updates
/// mode changes). The re-import must keep the network the controller already
/// discovered. Replacing it sent the network back through discovery with an empty
/// zone map while the running compute cluster kept stepping, so the update failed
/// with "requires 1 failure domains, but 0 valid domains were selected".
#[tokio::test]
async fn a_setup_rerun_keeps_the_discovered_network_failure_domains() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let deployment_id = import_create_new_network_and_discover(&fixture).await;

    let mut approval_required = aws_create_new_network_import_request(
        ["subnet-pub-a", "subnet-pub-b"],
        ["subnet-priv-a", "subnet-priv-b"],
    );
    approval_required.stack_settings.updates = UpdatesMode::ApprovalRequired;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &approval_required).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");

    let (deployment_status, network) = persisted_network(&fixture, &deployment_id).await;
    assert_eq!(
        deployment_status, "update-pending",
        "the settings change is reconciled"
    );
    assert_eq!(network.status, ResourceStatus::Running);
    let internal = network.internal_state.expect("network controller");
    assert_eq!(internal["state"], "ready");
    assert_eq!(
        internal["subnetsByFailureDomain"],
        discovered_failure_domains()
    );
    assert_eq!(internal["vpcId"], "vpc-0123456789abcdef0");
    assert_eq!(internal["natGatewayId"], "nat-0123456789abcdef0");
}

/// When the stack update hands off different subnets, the zones the controller
/// discovered for the old ones no longer describe the network, so it is discovered
/// again.
#[tokio::test]
async fn a_setup_rerun_with_new_subnets_rediscovers_failure_domains() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let deployment_id = import_create_new_network_and_discover(&fixture).await;

    let moved = aws_create_new_network_import_request(
        ["subnet-pub-a", "subnet-pub-c"],
        ["subnet-priv-a", "subnet-priv-c"],
    );
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &moved).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");

    let (_, network) = persisted_network(&fixture, &deployment_id).await;
    assert_eq!(network.status, ResourceStatus::Provisioning);
    let internal = network.internal_state.expect("network controller");
    assert_eq!(internal["state"], "discoveringSubnetFailureDomains");
    assert_eq!(internal["subnetsByFailureDomain"], serde_json::json!({}));
    assert_eq!(
        internal["publicSubnetIds"],
        serde_json::json!(["subnet-pub-a", "subnet-pub-c"])
    );
}

/// A release that introduces a brand-new frozen gate must not inherit a
/// fabricated declined answer: the gated resource is absent from the old
/// settled state because it did not exist yet, not because the deployer said
/// no. The new gate's first answer is recorded, not refused.
#[tokio::test]
async fn a_gate_introduced_by_a_later_release_records_its_first_answer_on_reimport() {
    // The old release has no gates anywhere, so nothing is ever recorded.
    let old_stack = Stack::new("imported".to_string())
        .add(
            Storage::new("assets".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .build();
    let fixture = make_fixture(Some(old_stack.clone())).await;

    let first = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &first).await;
    assert_eq!(status, StatusCode::CREATED, "body = {:#}", json);
    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();

    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    assert!(
        persisted
            .runtime_metadata
            .as_ref()
            .expect("runtime_metadata must be persisted")
            .persisted_gate_answers
            .is_empty(),
        "a gateless release records no answers"
    );

    // Settle at Running under the old release so the deployment is
    // re-importable and its baseline release is the one the state came from.
    fixture
        .deployment_store
        .reconcile(
            &alien_manager::auth::Subject::system(),
            ReconcileData {
                deployment_id: persisted.id.clone(),
                session: "test-reconcile".to_string(),
                execution_claim: None,
                state: DeploymentState {
                    status: DeploymentStatus::Running,
                    platform: persisted.platform,
                    current_release: Some(ReleaseInfo {
                        release_id: fixture.release_id.clone(),
                        version: None,
                        description: None,
                        stack: old_stack,
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    target_release: None,
                    stack_state: persisted.stack_state.clone(),
                    error: None,
                    environment_info: persisted.environment_info.clone(),
                    runtime_metadata: persisted.runtime_metadata.clone(),
                    retry_requested: false,
                    protocol_version: persisted.deployment_protocol_version,
                },
                update_heartbeat: false,
                suggested_delay_ms: None,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
                capabilities: vec![],
                operator_version: None,
                operations_report: None,
            },
        )
        .await
        .expect("deployment should reach a stable state before re-import");

    // The new release introduces the gated store.
    let new_release_id = fixture
        .state
        .release_store
        .create_release(
            &alien_manager::auth::Subject::system(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(
                    Platform::Aws,
                    stack_with_gated_storage("assets", "extras"),
                )]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap()
        .id;

    // The re-registration delivers the new gated store: its first answer.
    let mut accepted = aws_two_store_import_request("acme-prod", "us-east-1", "assets", "extras");
    accepted.release_id = Some(new_release_id);
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &accepted).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a brand-new gate records its first answer instead of colliding with \
         fabricated history; body = {json:#}"
    );

    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    assert_eq!(
        persisted
            .runtime_metadata
            .as_ref()
            .expect("runtime_metadata must be persisted")
            .persisted_gate_answers
            .get("extrasEnabled"),
        Some(&true),
        "the first answer for the new gate is recorded for later fixity"
    );
}

/// The registration's input values must agree with what the template
/// actually created: the gated store was delivered (the template's answer
/// was true) while the payload claims false. A live resource sharing that
/// gate would follow the contradicting value instead of the frozen answer,
/// so the import is refused outright.
#[tokio::test]
async fn an_import_whose_input_values_contradict_the_delivered_resources_is_refused() {
    let fixture = make_fixture(Some(stack_with_gated_storage("assets", "extras"))).await;

    let mut body = aws_two_store_import_request("acme-prod", "us-east-1", "assets", "extras");
    body.input_values =
        HashMap::from([("extrasEnabled".to_string(), serde_json::Value::Bool(false))]);

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "delivered resources are the template's answer; body = {json:#}"
    );
    assert_eq!(
        json.get("code").and_then(|code| code.as_str()),
        Some("FROZEN_GATE_ANSWER_CHANGED"),
        "body = {json:#}"
    );
}

fn stack_with_conditional_deployer_secret() -> Stack {
    let input = |id: &str, kind, when, required| alien_core::StackInputDefinition {
        id: id.to_string(),
        kind,
        when,
        provided_by: vec![alien_core::StackInputProvider::Deployer],
        required,
        label: id.to_string(),
        description: "test input".to_string(),
        placeholder: None,
        default: None,
        platforms: None,
        validation: None,
        generate: None,
        env: Vec::new(),
    };
    let mut stack = stack_with_storage("assets");
    stack.inputs = vec![
        input("useApi", alien_core::StackInputKind::Boolean, None, false),
        input(
            "apiKey",
            alien_core::StackInputKind::Secret,
            Some(alien_core::StackInputCondition {
                input: "useApi".to_string(),
                equals: true,
            }),
            false,
        ),
    ];
    stack
}

/// A value for a deployer secret whose condition is off is dropped, as on any import.
#[tokio::test]
async fn an_inactive_conditional_deployer_secret_value_is_dropped() {
    let fixture = make_fixture(Some(stack_with_conditional_deployer_secret())).await;
    let mut body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    body.input_values = HashMap::from([
        ("useApi".to_string(), serde_json::Value::Bool(false)),
        (
            "apiKey".to_string(),
            serde_json::Value::String("secret-value".to_string()),
        ),
    ]);
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
}

/// The same value for an active conditional deployer secret is still refused.
#[tokio::test]
async fn an_active_conditional_deployer_secret_value_is_refused() {
    let fixture = make_fixture(Some(stack_with_conditional_deployer_secret())).await;
    let mut body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    body.input_values = HashMap::from([
        ("useApi".to_string(), serde_json::Value::Bool(true)),
        (
            "apiKey".to_string(),
            serde_json::Value::String("secret-value".to_string()),
        ),
    ]);
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {json:#}");
}

/// A deployer secret lives only in the customer's own secret store, so an
/// import that carries its value is refused before anything is recorded.
#[tokio::test]
async fn an_import_carrying_a_deployer_secret_value_is_refused() {
    let mut stack = stack_with_storage("assets");
    stack.inputs = vec![alien_core::StackInputDefinition {
        id: "apiKey".to_string(),
        kind: alien_core::StackInputKind::Secret,
        when: None,
        provided_by: vec![alien_core::StackInputProvider::Deployer],
        required: true,
        label: "API key".to_string(),
        description: "Written by the deployer into their own secret store.".to_string(),
        placeholder: None,
        default: None,
        platforms: None,
        validation: None,
        generate: None,
        env: Vec::new(),
    }];
    let fixture = make_fixture(Some(stack)).await;

    let mut body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    body.input_values = HashMap::from([(
        "apiKey".to_string(),
        serde_json::Value::String("secret-value".to_string()),
    )]);

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {json:#}");
    let message = json
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or_default();
    assert!(
        message.contains("'API key' is a deployer secret"),
        "body = {json:#}"
    );
    assert!(
        !json.to_string().contains("secret-value"),
        "body = {json:#}"
    );
    let deployments = fixture
        .deployment_store
        .list_deployments(&alien_manager::auth::Subject::system(), &Default::default())
        .await
        .expect("deployments list");
    assert!(
        deployments
            .iter()
            .all(|deployment| deployment.name != "acme-prod"),
        "nothing is recorded"
    );
}

/// An actor built before `persistedGateAnswers` existed round-trips state
/// without the field, and the sync routes persist runtime metadata wholesale.
/// The recorded answers must survive such a write — a decline especially,
/// since nothing in the settled state can prove one after the fact.
#[tokio::test]
async fn a_write_back_without_the_answer_map_keeps_the_record_and_import_can_turn_it_on() {
    let fixture = make_fixture(Some(stack_with_gated_storage("assets", "extras"))).await;

    // The template omitted the gated store: a decline, recorded at import.
    let declined = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &declined).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();
    let deployment_token = parsed
        .deployment_token
        .expect("imported deployments must return a deployment token");

    let read_persisted = || async {
        fixture
            .deployment_store
            .get_deployment(
                &alien_manager::auth::Subject::system(),
                &parsed.deployment_id,
            )
            .await
            .unwrap()
            .expect("deployment must persist")
    };
    let persisted = read_persisted().await;
    assert_eq!(
        persisted
            .runtime_metadata
            .as_ref()
            .expect("runtime_metadata must be persisted")
            .persisted_gate_answers
            .get("extrasEnabled"),
        Some(&false),
        "the declined answer is recorded at import"
    );

    // An actor omitting an additive field: runtime metadata present, answer map absent
    // (serde skips the empty map, exactly like a client that never knew it).
    let mut stripped_metadata = persisted
        .runtime_metadata
        .clone()
        .expect("runtime_metadata must be persisted");
    stripped_metadata.persisted_gate_answers = Default::default();
    let state_without_map = DeploymentState {
        status: DeploymentStatus::Running,
        platform: persisted.platform,
        current_release: Some(ReleaseInfo {
            release_id: fixture.release_id.clone(),
            version: None,
            description: None,
            stack: stack_with_gated_storage("assets", "extras"),
            signed: None,
            signer_lists: Vec::new(),
        }),
        target_release: None,
        stack_state: persisted.stack_state.clone(),
        error: None,
        environment_info: persisted.environment_info.clone(),
        runtime_metadata: Some(stripped_metadata),
        retry_requested: false,
        protocol_version: persisted.deployment_protocol_version,
    };
    let (status, json) = post_sync(
        &fixture,
        &deployment_token,
        "/v1/sync/reconcile",
        serde_json::json!({
            "deploymentId": persisted.id,
            "session": "old-actor",
            "state": serde_json::to_value(&state_without_map).unwrap(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    assert_eq!(
        read_persisted()
            .await
            .runtime_metadata
            .as_ref()
            .expect("runtime_metadata must survive the write-back")
            .persisted_gate_answers
            .get("extrasEnabled"),
        Some(&false),
        "a write-back without the map must not erase the recorded decline"
    );

    // Harsher still: the write-back carries no runtime metadata at all.
    let mut state_without_metadata = state_without_map.clone();
    state_without_metadata.runtime_metadata = None;
    let (status, json) = post_sync(
        &fixture,
        &deployment_token,
        "/v1/sync/reconcile",
        serde_json::json!({
            "deploymentId": persisted.id,
            "session": "old-actor",
            "state": serde_json::to_value(&state_without_metadata).unwrap(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    assert_eq!(
        read_persisted()
            .await
            .runtime_metadata
            .as_ref()
            .expect("the recorded answers must be carried into a metadata-less write")
            .persisted_gate_answers
            .get("extrasEnabled"),
        Some(&false),
        "a metadata-less write-back must not erase the recorded decline"
    );

    // A stale map that contradicts the record loses to it, key by key.
    let mut contradicting_metadata = persisted
        .runtime_metadata
        .clone()
        .expect("runtime_metadata must be persisted");
    contradicting_metadata
        .persisted_gate_answers
        .insert("extrasEnabled".to_string(), true);
    let mut state_with_flip = state_without_map.clone();
    state_with_flip.runtime_metadata = Some(contradicting_metadata);
    let (status, json) = post_sync(
        &fixture,
        &deployment_token,
        "/v1/sync/reconcile",
        serde_json::json!({
            "deploymentId": persisted.id,
            "session": "old-actor",
            "state": serde_json::to_value(&state_with_flip).unwrap(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    assert_eq!(
        read_persisted()
            .await
            .runtime_metadata
            .as_ref()
            .expect("runtime_metadata must survive the write-back")
            .persisted_gate_answers
            .get("extrasEnabled"),
        Some(&false),
        "a contradicting write-back must not flip the recorded answer"
    );

    // The pull path runs the same preservation: `/v1/sync` with a report
    // that lacks the map.
    let (status, json) = post_sync(
        &fixture,
        &deployment_token,
        "/v1/sync",
        serde_json::json!({
            "deploymentId": persisted.id,
            "currentState": serde_json::to_value(&state_without_map).unwrap(),
            "maxSupportedDeploymentProtocolVersion": alien_core::MAX_SUPPORTED_DEPLOYMENT_PROTOCOL_VERSION,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    assert_eq!(
        read_persisted()
            .await
            .runtime_metadata
            .as_ref()
            .expect("runtime_metadata must survive the agent report")
            .persisted_gate_answers
            .get("extrasEnabled"),
        Some(&false),
        "an agent report without the map must not erase the recorded decline"
    );

    // Setup delivering the store now is an explicit yes: a recorded decline
    // becomes a yes, and the new answer is what later updates are held to.
    let accepting = aws_two_store_import_request("acme-prod", "us-east-1", "assets", "extras");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &accepting).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "setup may turn a recorded decline into a yes; body = {json:#}"
    );
    assert_eq!(
        read_persisted()
            .await
            .runtime_metadata
            .as_ref()
            .expect("runtime_metadata must be persisted")
            .persisted_gate_answers
            .get("extrasEnabled"),
        Some(&true),
        "the new answer is recorded"
    );
}

/// A declined-gate deployment, imported by setup and then stored as a direct setup deployment,
/// as the reconcile route sees it.
struct DeclinedGateDeployment {
    fixture: Fixture,
    deployment_id: String,
    deployment_token: String,
    persisted: alien_manager::traits::DeploymentRecord,
    stack: Stack,
}

impl DeclinedGateDeployment {
    async fn import() -> Self {
        Self::import_stack(stack_with_gated_storage("assets", "extras")).await
    }

    async fn import_stack(stack: Stack) -> Self {
        let fixture = make_fixture(Some(stack.clone())).await;
        let declined = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &declined).await;
        assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
        let parsed: StackImportResponse = serde_json::from_value(json).unwrap();
        let persisted = fixture
            .deployment_store
            .get_deployment(
                &alien_manager::auth::Subject::system(),
                &parsed.deployment_id,
            )
            .await
            .unwrap()
            .expect("deployment must persist");
        let this = Self {
            deployment_token: parsed.deployment_token.expect("deployment token"),
            deployment_id: parsed.deployment_id,
            persisted,
            stack,
            fixture,
        };
        assert_eq!(this.answer().await, Some(false));
        this
    }

    async fn answer(&self) -> Option<bool> {
        self.fixture
            .deployment_store
            .get_deployment(&alien_manager::auth::Subject::system(), &self.deployment_id)
            .await
            .unwrap()
            .expect("deployment must persist")
            .runtime_metadata
            .expect("runtime_metadata must be persisted")
            .persisted_gate_answers
            .get("extrasEnabled")
            .copied()
    }

    /// Store the deployment as a direct setup one and lock it for session `setup-run`.
    async fn lock(&self, mode: alien_manager::traits::DeploymentAcquireMode) {
        let mut stored_metadata = self.persisted.runtime_metadata.clone().unwrap();
        stored_metadata.initial_setup_authority = alien_core::InitialSetupAuthority::DirectSetup;
        self.fixture
            .deployment_store
            .reconcile(
                &alien_manager::auth::Subject::system(),
                ReconcileData {
                    deployment_id: self.deployment_id.clone(),
                    session: "setup-run".to_string(),
                    execution_claim: None,
                    state: self.state(
                        DeploymentStatus::Running,
                        stored_metadata,
                        self.persisted.stack_state.clone(),
                    ),
                    update_heartbeat: false,
                    suggested_delay_ms: None,
                    heartbeats: vec![],
                    observed_inventory_batches: vec![],
                    capabilities: vec![],
                    operator_version: None,
                    operations_report: None,
                },
            )
            .await
            .expect("stored record becomes a direct setup deployment");
        let acquired = self
            .fixture
            .deployment_store
            .acquire(
                &alien_manager::auth::Subject::system(),
                "setup-run",
                &alien_manager::traits::DeploymentFilter {
                    deployment_ids: Some(vec![self.deployment_id.clone()]),
                    statuses: Some(vec!["running".to_string()]),
                    acquire_mode: Some(mode),
                    ..Default::default()
                },
                1,
            )
            .await
            .expect("the deployment is acquired");
        assert_eq!(acquired.len(), 1, "the session holds the lock");
    }

    fn state(
        &self,
        status: DeploymentStatus,
        metadata: RuntimeMetadata,
        stack_state: Option<StackState>,
    ) -> DeploymentState {
        DeploymentState {
            status,
            platform: self.persisted.platform,
            current_release: Some(ReleaseInfo {
                release_id: self.fixture.release_id.clone(),
                version: None,
                description: None,
                stack: self.stack.clone(),
                signed: None,
                signer_lists: Vec::new(),
            }),
            target_release: None,
            stack_state,
            error: None,
            environment_info: self.persisted.environment_info.clone(),
            runtime_metadata: Some(metadata),
            retry_requested: false,
            protocol_version: self.persisted.deployment_protocol_version,
        }
    }

    /// Report the gate answered yes with direct setup authority. `listed` puts the gated stores
    /// in the prepared stack; `delivered` names the stores the stack state shows as installed.
    /// Returns the state the manager answers with.
    async fn report(
        &self,
        token: &str,
        status: DeploymentStatus,
        listed: bool,
        delivered: &[&str],
    ) -> serde_json::Value {
        let mut metadata = self.persisted.runtime_metadata.clone().unwrap();
        metadata
            .persisted_gate_answers
            .insert("extrasEnabled".to_string(), true);
        metadata.initial_setup_authority = alien_core::InitialSetupAuthority::DirectSetup;
        if listed {
            metadata.prepared_stack = Some(self.stack.clone());
        }
        let mut stack_state = self.persisted.stack_state.clone();
        for id in delivered {
            let state = stack_state.as_mut().unwrap();
            let installed = state.resources["assets"].clone();
            state.resources.insert(id.to_string(), installed);
        }
        let body = serde_json::json!({
            "deploymentId": self.deployment_id,
            "session": "setup-run",
            "state": serde_json::to_value(self.state(status, metadata, stack_state)).unwrap(),
        });
        let (status, json) = post_sync(&self.fixture, token, "/v1/sync/reconcile", body).await;
        assert_eq!(status, StatusCode::OK, "body = {json:#}");
        json["current"].clone()
    }
}

/// A report claiming a setup run through its own fields, for a stored record that is not in
/// setup, saves nothing.
#[tokio::test]
async fn a_forged_setup_report_cannot_turn_a_recorded_decline_into_a_yes() {
    let env = DeclinedGateDeployment::import().await;
    assert_eq!(
        env.persisted
            .runtime_metadata
            .as_ref()
            .unwrap()
            .initial_setup_authority,
        alien_core::InitialSetupAuthority::ImportedHandoff
    );
    let token = env.fixture.dg_token.clone();
    for (listed, delivered) in [(false, &[][..]), (true, &[][..]), (true, &["extras"][..])] {
        env.report(&token, DeploymentStatus::InitialSetup, listed, delivered)
            .await;
        assert_eq!(env.answer().await, Some(false), "{listed} {delivered:?}");
    }
}

/// Holding the lock in runtime mode and listing the gated store in the prepared stack is not
/// a setup run: only a store the report shows as installed is.
#[tokio::test]
async fn a_runtime_lock_holder_cannot_turn_a_recorded_decline_into_a_yes() {
    let env = DeclinedGateDeployment::import().await;
    env.lock(alien_manager::traits::DeploymentAcquireMode::Runtime)
        .await;
    let token = env.fixture.dg_token.clone();
    env.report(&token, DeploymentStatus::InitialSetup, true, &[])
        .await;
    assert_eq!(env.answer().await, Some(false));
}

/// The stored setup run's report saves the yes once the store is delivered, and not before.
#[tokio::test]
async fn a_setup_run_report_with_the_store_delivered_turns_a_recorded_decline_into_a_yes() {
    let env = DeclinedGateDeployment::import().await;
    env.lock(alien_manager::traits::DeploymentAcquireMode::SetupRun)
        .await;
    let token = env.fixture.dg_token.clone();

    // The prepared stack lists the store but nothing is installed yet.
    env.report(&token, DeploymentStatus::InitialSetup, true, &[])
        .await;
    assert_eq!(env.answer().await, Some(false));

    // Delivered, but reported as a running deployment rather than a setup handoff.
    env.report(&token, DeploymentStatus::Running, true, &["extras"])
        .await;
    assert_eq!(env.answer().await, Some(false));

    // The deployment's own token cannot.
    env.report(
        &env.deployment_token.clone(),
        DeploymentStatus::InitialSetup,
        true,
        &["extras"],
    )
    .await;
    assert_eq!(env.answer().await, Some(false));

    // The setup handoff with the store delivered is saved.
    env.report(&token, DeploymentStatus::InitialSetup, true, &["extras"])
        .await;
    assert_eq!(env.answer().await, Some(true));
}

fn returned_answer(state: &serde_json::Value) -> Option<bool> {
    state["runtimeMetadata"]["persistedGateAnswers"]["extrasEnabled"].as_bool()
}

/// Two stores behind one gate cannot both show as delivered at the first checkpoint. The
/// stored answer waits for both, while the state handed back keeps the setup run's choice so
/// it goes on creating the second store.
#[tokio::test]
async fn a_setup_yes_is_stored_when_the_last_gated_store_is_delivered() {
    let env = DeclinedGateDeployment::import_stack(stack_with_two_gated_stores()).await;
    env.lock(alien_manager::traits::DeploymentAcquireMode::SetupRun)
        .await;
    let token = env.fixture.dg_token.clone();

    let first = env
        .report(&token, DeploymentStatus::InitialSetup, true, &["extras"])
        .await;
    assert_eq!(env.answer().await, Some(false), "one of two is not enough");
    assert_eq!(
        returned_answer(&first),
        Some(true),
        "the run keeps its choice"
    );

    // What the runner sends next carries the returned choice; nothing in it counts as proof.
    let second = env
        .report(
            &token,
            DeploymentStatus::InitialSetup,
            true,
            &["extras", "extras-replica"],
        )
        .await;
    assert_eq!(env.answer().await, Some(true));
    assert_eq!(returned_answer(&second), Some(true));

    // A later update asking for the same answer is held to the stored one without complaint.
    let stored = env
        .fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), &env.deployment_id)
        .await
        .unwrap()
        .unwrap()
        .runtime_metadata
        .unwrap()
        .persisted_gate_answers;
    alien_deployment::enforce_frozen_gate_fixity(alien_deployment::FrozenGateFixityCheck {
        persisted: &stored,
        stack: &env.stack,
        still_frozen_gating: &alien_deployment::frozen_gating_inputs(&env.stack, Platform::Aws),
        existing_resource_ids: &Default::default(),
        input_values: &HashMap::from([("extrasEnabled".to_string(), serde_json::json!(true))]),
    })
    .expect("a later update asking for true is not a changed answer");
}

/// A partial delivery never stores the yes, whoever reports next.
#[tokio::test]
async fn a_partly_delivered_setup_yes_stays_declined_for_other_callers() {
    let env = DeclinedGateDeployment::import_stack(stack_with_two_gated_stores()).await;
    env.lock(alien_manager::traits::DeploymentAcquireMode::SetupRun)
        .await;
    let token = env.fixture.dg_token.clone();
    env.report(&token, DeploymentStatus::InitialSetup, true, &["extras"])
        .await;
    assert_eq!(env.answer().await, Some(false));

    // The deployment's own token reports everything delivered.
    let own = env
        .report(
            &env.deployment_token.clone(),
            DeploymentStatus::InitialSetup,
            true,
            &["extras", "extras-replica"],
        )
        .await;
    assert_eq!(env.answer().await, Some(false));
    assert_eq!(
        returned_answer(&own),
        Some(false),
        "no choice is handed back"
    );

    // A caller without the lock does the same.
    let other = {
        let mut body_state = env.persisted.runtime_metadata.clone().unwrap();
        body_state
            .persisted_gate_answers
            .insert("extrasEnabled".to_string(), true);
        body_state.initial_setup_authority = alien_core::InitialSetupAuthority::DirectSetup;
        let mut stack_state = env.persisted.stack_state.clone();
        for id in ["extras", "extras-replica"] {
            let state = stack_state.as_mut().unwrap();
            let installed = state.resources["assets"].clone();
            state.resources.insert(id.to_string(), installed);
        }
        serde_json::json!({
            "deploymentId": env.deployment_id,
            "session": "someone-else",
            "state": serde_json::to_value(env.state(
                DeploymentStatus::InitialSetup,
                body_state,
                stack_state,
            )).unwrap(),
        })
    };
    let (status, json) = post_sync(&env.fixture, &token, "/v1/sync/reconcile", other).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    assert_eq!(env.answer().await, Some(false));
    assert_eq!(returned_answer(&json["current"]), Some(false));
}

fn stack_with_storage_and_generated_secret(resource_id: &str) -> Stack {
    Stack::new("imported".to_string())
        .add(
            Storage::new(resource_id.to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .inputs(vec![alien_core::StackInputDefinition {
            id: "databasePassword".to_string(),
            kind: alien_core::StackInputKind::Secret,
            when: None,
            provided_by: vec![alien_core::StackInputProvider::Developer],
            required: true,
            label: "Database password".to_string(),
            description: "Password the app uses for its database.".to_string(),
            placeholder: None,
            default: None,
            platforms: None,
            validation: None,
            generate: Some(alien_core::StackInputGenerate { length: 48 }),
            env: vec![],
        }])
        .build()
}

/// A generated secret is created by the first registration and survives a
/// re-registration whose setup artifact (which never carries it) replaces the
/// stored input values.
#[tokio::test]
async fn a_generated_secret_is_created_once_and_kept_across_reimport() {
    let stack = stack_with_storage_and_generated_secret("assets");
    let fixture = make_fixture(Some(stack.clone())).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");

    let (s1, j1) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(s1, StatusCode::CREATED, "body = {:#}", j1);
    let first: StackImportResponse = serde_json::from_value(j1).unwrap();
    let imported = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &first.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    let generated = imported.input_values["databasePassword"]
        .as_str()
        .expect("the generated value is stored as a string")
        .to_string();
    assert_eq!(generated.len(), 48);
    assert!(generated.bytes().all(|byte| byte.is_ascii_alphanumeric()));

    fixture
        .deployment_store
        .reconcile(
            &alien_manager::auth::Subject::system(),
            ReconcileData {
                deployment_id: imported.id,
                session: "test-reconcile".to_string(),
                execution_claim: None,
                state: DeploymentState {
                    status: DeploymentStatus::Running,
                    platform: imported.platform,
                    current_release: Some(ReleaseInfo {
                        release_id: fixture.release_id.clone(),
                        version: None,
                        description: None,
                        stack,
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    target_release: None,
                    stack_state: imported.stack_state,
                    error: None,
                    environment_info: imported.environment_info,
                    runtime_metadata: imported.runtime_metadata,
                    retry_requested: false,
                    protocol_version: imported.deployment_protocol_version,
                },
                update_heartbeat: false,
                suggested_delay_ms: None,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
                capabilities: vec![],
                operator_version: None,
                operations_report: None,
            },
        )
        .await
        .expect("deployment should reach a stable state before re-import");

    let mut body = body;
    body.resources[0].import_data = serde_json::to_value(AwsStorageImportData {
        bucket_name: "acme-imports-v2".to_string(),
        bucket_arn: "arn:aws:s3:::acme-imports-v2".to_string(),
    })
    .unwrap();
    let (s2, j2) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(s2, StatusCode::OK, "body = {:#}", j2);

    let reimported = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &first.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    assert_eq!(
        reimported.status, "update-pending",
        "the re-import was applied"
    );
    assert_eq!(
        reimported.input_values["databasePassword"], generated,
        "re-registration must not rotate the generated secret"
    );
}

/// A generated secret belongs to the developer; a setup registration that
/// tries to set one is refused before anything is created.
#[tokio::test]
async fn setup_cannot_set_a_generated_secret() {
    let fixture = make_fixture(Some(stack_with_storage_and_generated_secret("assets"))).await;
    let mut body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    body.input_values = HashMap::from([(
        "databasePassword".to_string(),
        serde_json::json!("chosen-by-setup-caller-0123456789"),
    )]);

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {:#}", json);
    assert!(
        json.to_string().contains(
            "Stack input 'databasePassword' is generated by Alien and cannot be set by setup"
        ),
        "body = {:#}",
        json
    );
    let existing = fixture
        .deployment_store
        .get_deployment_by_name(
            &alien_manager::auth::Subject::system(),
            &fixture.deployment_group_id,
            "acme-prod",
        )
        .await
        .unwrap();
    assert!(existing.is_none(), "nothing is created");
}

#[tokio::test]
async fn registration_validates_active_conditional_values() {
    for (enabled, value, expected) in [
        (false, serde_json::json!(42), StatusCode::CREATED),
        (true, serde_json::json!("bad"), StatusCode::BAD_REQUEST),
        (
            true,
            serde_json::json!("https://example.test"),
            StatusCode::CREATED,
        ),
    ] {
        let mut stack = stack_with_storage_and_generated_secret("assets");
        stack.inputs = serde_json::from_value(serde_json::json!([
            {"id":"endpoint", "kind":"string", "providedBy":["deployer"], "required":true,
             "label":"Endpoint", "description":"Service endpoint", "validation":{"format":"url"},
             "when":{"input":"enabled","equals":true}},
            {"id":"enabled", "kind":"boolean", "providedBy":["deployer"], "required":true,
             "label":"Enabled", "description":"Enable service"}
        ]))
        .unwrap();
        let fixture = make_fixture(Some(stack)).await;
        let mut body = aws_s3_import_request(
            "conditional-import",
            "us-east-1",
            "assets",
            "example-imports",
        );
        body.input_values = HashMap::from([
            ("enabled".into(), serde_json::json!(enabled)),
            ("endpoint".into(), value.clone()),
        ]);
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
        assert_eq!(status, expected, "import enabled={enabled}: {json:#}");
        if expected == StatusCode::BAD_REQUEST {
            assert!(json.to_string().contains("endpoint"));
        }
        let (status, json) = post_initialize(
            &fixture,
            serde_json::json!({
                "name":"conditional-initialize", "platform":"aws", "initialDesiredRelease":"active",
                "inputValues":{"enabled":enabled,"endpoint":value}
            }),
        )
        .await;
        assert_eq!(status, expected, "initialize enabled={enabled}: {json:#}");
        if expected == StatusCode::BAD_REQUEST {
            assert!(json.to_string().contains("endpoint"));
        }
        let router = alien_manager::routes::deployments::router().with_state(fixture.state.clone());
        let request = Request::builder()
            .method("POST")
            .uri("/v1/deployments")
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                header::AUTHORIZATION,
                format!("Bearer {}", fixture.dg_token),
            )
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "name":"conditional-create", "platform":"aws", "inputValues":body.input_values
                }))
                .unwrap(),
            ))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(
            status,
            expected,
            "create enabled={enabled}: {}",
            String::from_utf8_lossy(&bytes)
        );
    }
}

async fn post_initialize(
    fixture: &Fixture,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let router = alien_manager::routes::sync::initialize_router().with_state(fixture.state.clone());
    let request = Request::builder()
        .method("POST")
        .uri("/v1/initialize")
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", fixture.dg_token),
        )
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

/// A deployment an agent registers with its group token starts on the active
/// release and gets the generated secret from that release's stack.
#[tokio::test]
async fn initialize_generates_the_secret_from_the_starting_release() {
    let fixture = make_fixture(Some(stack_with_storage_and_generated_secret("assets"))).await;

    let (status, json) = post_initialize(
        &fixture,
        serde_json::json!({
            "name": "edge-agent",
            "platform": "aws",
            "initialDesiredRelease": "active",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");

    let deployment = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            json["deploymentId"].as_str().expect("deployment id"),
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    assert_eq!(deployment.desired_release_id, fixture.release_id);
    let generated = deployment.input_values["databasePassword"]
        .as_str()
        .expect("the generated value is stored as a string");
    assert_eq!(generated.len(), 48);
    assert!(generated.bytes().all(|byte| byte.is_ascii_alphanumeric()));
}

/// Install values come from the deployer, who may not choose a generated
/// secret; initialize refuses them before creating anything.
#[tokio::test]
async fn initialize_refuses_a_deployer_value_for_a_generated_secret() {
    let fixture = make_fixture(Some(stack_with_storage_and_generated_secret("assets"))).await;

    let (status, json) = post_initialize(
        &fixture,
        serde_json::json!({
            "name": "edge-agent",
            "platform": "aws",
            "initialDesiredRelease": "none",
            "inputValues": { "databasePassword": "chosen-by-deployer-0123456789" },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {json:#}");
    assert!(
        json.to_string()
            .contains("Stack input 'databasePassword' is generated by Alien"),
        "body = {json:#}"
    );
    let existing = fixture
        .deployment_store
        .get_deployment_by_name(
            &alien_manager::auth::Subject::system(),
            &fixture.deployment_group_id,
            "edge-agent",
        )
        .await
        .unwrap();
    assert!(existing.is_none(), "nothing is created");
}

fn protected_registration(name: &str, release_name: Option<&str>) -> serde_json::Value {
    let mut body = serde_json::json!({
        "name": name, "platform": "kubernetes", "initialDesiredRelease": "none",
        "stackSettings": { "signing": {
            "fingerprint": format!("SHA256:{}", "9f".repeat(32)),
            "channel": "production",
        } },
    });
    if let Some(release_name) = release_name {
        body["helmRelease"] = serde_json::json!({ "name": release_name, "namespace": "shop" });
    }
    body
}

fn with_signing_store(fixture: &mut Fixture) {
    fixture.state.signing = Some(Arc::new(SqliteSigningStore::new(fixture.db.clone())));
}

async fn stored_signing(fixture: &Fixture, name: &str) -> Option<alien_core::StackSigning> {
    fixture
        .deployment_store
        .get_deployment_by_name(
            &alien_manager::auth::Subject::system(),
            &fixture.deployment_group_id,
            name,
        )
        .await
        .unwrap()
        .expect("deployment must persist")
        .stack_settings
        .and_then(|settings| settings.signing)
}

#[tokio::test]
async fn a_protected_install_registers_with_the_signing_it_pinned() {
    let mut fixture = make_fixture(None).await;
    with_signing_store(&mut fixture);
    let (status, body) = post_initialize(
        &fixture,
        protected_registration("shop-operator", Some("shop-operator")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body = {body:#}");
    let signing = stored_signing(&fixture, "shop-operator")
        .await
        .expect("the manager records the protection the install reported");
    assert_eq!(signing.channel, "production");
    assert_eq!(signing.fingerprint, format!("SHA256:{}", "9f".repeat(32)));

    let (status, body) = post_initialize(
        &fixture,
        protected_registration("shop-operator", Some("shop-operator")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "same settings again: {body:#}");
}

#[tokio::test]
async fn a_manager_without_signer_lists_refuses_a_protected_registration() {
    let fixture = make_fixture(None).await;
    let (status, body) = post_initialize(
        &fixture,
        protected_registration("shop-operator", Some("shop-operator")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {body:#}");
    assert!(body.to_string().contains("signer lists"), "{body:#}");
}

#[tokio::test]
async fn a_protected_registration_must_name_its_helm_release() {
    let mut fixture = make_fixture(None).await;
    with_signing_store(&mut fixture);
    let (status, body) =
        post_initialize(&fixture, protected_registration("shop-operator", None)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {body:#}");
    assert!(body.to_string().contains("Helm release"), "{body:#}");

    let mut malformed = protected_registration("shop-operator", Some("shop-operator"));
    malformed["stackSettings"]["signing"]["fingerprint"] = serde_json::json!("not a fingerprint");
    let (status, body) = post_initialize(&fixture, malformed).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {body:#}");
}

#[tokio::test]
async fn a_registration_cannot_change_the_protection_of_an_existing_deployment() {
    let mut fixture = make_fixture(None).await;
    with_signing_store(&mut fixture);
    let plain = serde_json::json!({
        "name": "plain-operator", "platform": "kubernetes", "initialDesiredRelease": "none",
    });
    let (status, body) = post_initialize(&fixture, plain).await;
    assert_eq!(status, StatusCode::CREATED, "body = {body:#}");

    let (status, body) = post_initialize(
        &fixture,
        protected_registration("plain-operator", Some("plain-operator")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {body:#}");
    assert_eq!(stored_signing(&fixture, "plain-operator").await, None);

    let (status, _) = post_initialize(
        &fixture,
        protected_registration("shop-operator", Some("shop-operator")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let unprotected_again = serde_json::json!({
        "name": "shop-operator", "platform": "kubernetes", "initialDesiredRelease": "none",
    });
    let (status, body) = post_initialize(&fixture, unprotected_again).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {body:#}");
    assert!(stored_signing(&fixture, "shop-operator").await.is_some());
}

#[tokio::test]
async fn initialize_cannot_supply_trusted_stored_secret_presence() {
    let fixture = make_fixture(None).await;
    let (status, response) = post_initialize(
        &fixture,
        serde_json::json!({
            "name": "demo-presence", "platform": "aws", "initialDesiredRelease": "none",
            "storedSecretInputIds": ["apiKey"],
            "deploymentConfig": { "storedSecretInputIds": ["apiKey"] }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body = {response:#}");
    let deployment = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            response["deploymentId"].as_str().expect("deployment id"),
        )
        .await
        .unwrap()
        .expect("deployment must persist");
    assert!(deployment.deployment_config.is_none());
    assert!(deployment.input_values.is_empty());
    assert!(deployment.desired_release_id.is_none());
}

#[tokio::test]
async fn runtime_reports_cannot_grant_automatic_setup_to_an_imported_installation() {
    let stack = stack_with_storage("assets");
    let fixture = make_fixture(Some(stack.clone())).await;
    let body = aws_s3_import_request("manual-installation", "us-east-1", "assets", "test-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let imported: StackImportResponse = serde_json::from_value(json).unwrap();
    let token = imported.deployment_token.unwrap();
    let stored = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &imported.deployment_id,
        )
        .await
        .unwrap()
        .unwrap();
    let mut metadata = stored.runtime_metadata.clone().unwrap();
    metadata.automatic_setup = true;
    let reported = DeploymentState {
        status: DeploymentStatus::Running,
        platform: stored.platform,
        current_release: Some(ReleaseInfo {
            release_id: fixture.release_id.clone(),
            version: None,
            description: None,
            stack,
            signed: None,
            signer_lists: Vec::new(),
        }),
        target_release: None,
        stack_state: stored.stack_state,
        error: None,
        environment_info: stored.environment_info,
        runtime_metadata: Some(metadata),
        retry_requested: false,
        protocol_version: stored.deployment_protocol_version,
    };
    let (status, json) = post_sync(&fixture, &token, "/v1/sync/reconcile", serde_json::json!({
        "deploymentId": imported.deployment_id, "session": "runtime-grant-attempt", "state": reported,
        "updateHeartbeat": false
    })).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &imported.deployment_id,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!persisted.runtime_metadata.unwrap().automatic_setup);
}

#[tokio::test]
async fn imported_installations_cannot_request_automatic_setup() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let mut request =
        aws_s3_import_request("manual-installation", "us-east-1", "assets", "test-imports");
    request.stack_settings.setup_management = alien_core::SetupManagement::Automatic;
    let (status, body) = post_import(&fixture, Some(&fixture.dg_token), &request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body:#}");
    let deployments = fixture
        .deployment_store
        .list_deployments(&alien_manager::auth::Subject::system(), &Default::default())
        .await
        .unwrap();
    assert!(deployments.is_empty());
}

#[tokio::test]
async fn reserved_manual_setup_management_must_match_registration() {
    assert_reserved_setup_management("manual", false, ImportSourceKind::Terraform).await;
}

#[tokio::test]
async fn reserved_automatic_setup_management_must_match_registration() {
    assert_reserved_setup_management("automatic", false, ImportSourceKind::Terraform).await;
}

#[tokio::test]
async fn installed_manual_setup_management_must_match_registration() {
    for source in [
        ImportSourceKind::Terraform,
        ImportSourceKind::CloudFormation,
    ] {
        assert_reserved_setup_management("manual", true, source).await;
    }
}

#[tokio::test]
async fn installed_automatic_setup_management_must_match_registration() {
    for source in [
        ImportSourceKind::Terraform,
        ImportSourceKind::CloudFormation,
    ] {
        assert_reserved_setup_management("automatic", true, source).await;
    }
}

async fn assert_reserved_setup_management(
    reserved_mode: &str,
    installed: bool,
    source: ImportSourceKind,
) {
    // None covers old payloads that omit setupManagement; they mean manual.
    for requested_mode in [None, Some("manual"), Some("automatic")] {
        let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
        let settings: StackSettings = serde_json::from_value(serde_json::json!({
            "setupManagement": reserved_mode
        }))
        .unwrap();
        let mut reserved = fixture
            .deployment_store
            .create_with_state(
                &alien_manager::auth::Subject::system(),
                CreateImportedDeploymentParams {
                    name: "setup-management".into(),
                    deployment_group_id: fixture.deployment_group_id.clone(),
                    platform: Platform::Aws,
                    deployment_protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                    base_platform: None,
                    stack_settings: settings.clone(),
                    stack_state: StackState::new(Platform::Aws),
                    environment_info: None,
                    runtime_metadata: RuntimeMetadata::default(),
                    status: "pending".into(),
                    current_release_id: None,
                    desired_release_id: None,
                    import_source: Some(source),
                    setup_metadata: Some(serde_json::json!({
                        "setupReservation": { "releaseId": fixture.release_id }
                    })),
                    setup_target: "aws".into(),
                    setup_fingerprint: "test".into(),
                    setup_fingerprint_version: 1,
                    deployment_token: None,
                    management_config: None,
                    input_values: Default::default(),
                },
            )
            .await
            .unwrap();
        if installed {
            let mut initial = if reserved_mode == "automatic" {
                aws_remote_management_import_request(
                    "setup-management",
                    "us-west-2",
                    "management",
                    "test-account",
                )
            } else {
                aws_s3_import_request("setup-management", "us-west-2", "assets", "acme-assets")
            };
            initial.source_kind = Some(source);
            initial.stack_settings.setup_management = settings.setup_management;
            let (status, body) = post_import(&fixture, Some(&fixture.dg_token), &initial).await;
            assert_eq!(status, StatusCode::OK, "{body:#}");
            let imported = fixture
                .deployment_store
                .get_deployment(&alien_manager::auth::Subject::system(), &reserved.id)
                .await
                .unwrap()
                .unwrap();
            fixture
                .deployment_store
                .reconcile(
                    &alien_manager::auth::Subject::system(),
                    ReconcileData {
                        deployment_id: reserved.id.clone(),
                        session: "setup-completed".into(),
                        execution_claim: None,
                        state: DeploymentState {
                            status: DeploymentStatus::Running,
                            platform: Platform::Aws,
                            current_release: Some(ReleaseInfo {
                                release_id: fixture.release_id.clone(),
                                version: None,
                                description: None,
                                stack: stack_with_storage("assets"),
                                signed: None,
                                signer_lists: Vec::new(),
                            }),
                            target_release: None,
                            stack_state: imported.stack_state,
                            error: None,
                            environment_info: imported.environment_info,
                            runtime_metadata: imported.runtime_metadata,
                            retry_requested: false,
                            protocol_version: imported.deployment_protocol_version,
                        },
                        update_heartbeat: false,
                        suggested_delay_ms: None,
                        heartbeats: vec![],
                        observed_inventory_batches: vec![],
                        capabilities: vec![],
                        operator_version: None,
                        operations_report: None,
                    },
                )
                .await
                .unwrap();
            reserved = fixture
                .deployment_store
                .get_deployment(&alien_manager::auth::Subject::system(), &reserved.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(reserved.status, "running");
            assert_eq!(
                reserved.runtime_metadata.as_ref().unwrap().automatic_setup,
                reserved_mode == "automatic"
            );
        }
        let mut request = if requested_mode == Some("automatic") {
            aws_remote_management_import_request(
                "setup-management",
                "us-west-2",
                "management",
                "test-account",
            )
        } else {
            aws_s3_import_request("setup-management", "us-west-2", "assets", "acme-assets")
        };
        request.source_kind = Some(source);
        let mut request = serde_json::to_value(request).unwrap();
        if let Some(mode) = requested_mode {
            request["stackSettings"]["setupManagement"] = mode.into();
        } else {
            request["stackSettings"]
                .as_object_mut()
                .unwrap()
                .remove("setupManagement");
        }
        let (status, body) = post_import_json(&fixture, Some(&fixture.dg_token), request).await;
        let installed = fixture
            .deployment_store
            .get_deployment(&alien_manager::auth::Subject::system(), &reserved.id)
            .await
            .unwrap()
            .unwrap();
        let requested_mode = requested_mode.unwrap_or("manual");
        if requested_mode != reserved_mode {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body:#}");
            let expected = format!(
                    "This setup artifact was built for {requested_mode} setup, but the deployment was prepared for {reserved_mode} setup. Regenerate the setup artifact for the requested setup management."
                );
            assert_eq!(body["message"], expected, "{body:#}");
            assert_eq!(installed.status, reserved.status);
            assert_eq!(
                serde_json::to_value(&installed.stack_settings).unwrap(),
                serde_json::to_value(&reserved.stack_settings).unwrap()
            );
            assert_eq!(
                serde_json::to_value(&installed.stack_state).unwrap(),
                serde_json::to_value(&reserved.stack_state).unwrap()
            );
            assert_eq!(installed.setup_metadata, reserved.setup_metadata);
            assert_eq!(
                serde_json::to_value(&installed.runtime_metadata).unwrap(),
                serde_json::to_value(&reserved.runtime_metadata).unwrap()
            );
        } else {
            assert_eq!(status, StatusCode::OK, "{body:#}");
            assert_eq!(body["deploymentId"], reserved.id);
            assert_eq!(
                installed.stack_settings.unwrap().setup_management,
                reserved.stack_settings.unwrap().setup_management
            );
            assert_ne!(installed.status, "pending");
        }
    }
}

#[tokio::test]
async fn automatic_registration_requires_approval_and_defers_application_resources() {
    for (platform, approved) in [
        (Platform::Aws, false),
        (Platform::Aws, true),
        (Platform::Azure, false),
        (Platform::Azure, true),
    ] {
        let source_stack = if platform == Platform::Azure {
            Stack::new("imported".to_string())
                .add_with_remote_access(
                    Storage::new("archive".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .add(
                    ServiceAccount::new("execution-sa".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .build()
        } else {
            stack_with_storage("archive")
        };
        let fixture = make_fixture_for_platform(platform, Some(source_stack.clone())).await;
        let release_id = fixture.release_id.clone().unwrap();
        let settings = StackSettings {
            setup_management: if approved {
                alien_core::SetupManagement::Automatic
            } else {
                alien_core::SetupManagement::Manual
            },
            ..StackSettings::default()
        };
        let reserved = fixture
            .deployment_store
            .create_with_state(
                &alien_manager::auth::Subject::system(),
                CreateImportedDeploymentParams {
                    name: "own-application".into(),
                    deployment_group_id: fixture.deployment_group_id.clone(),
                    platform,
                    deployment_protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                    base_platform: None,
                    stack_settings: settings,
                    stack_state: StackState::new(platform),
                    environment_info: None,
                    runtime_metadata: RuntimeMetadata::default(),
                    status: "pending".into(),
                    current_release_id: None,
                    desired_release_id: None,
                    import_source: Some(if platform == Platform::Azure {
                        ImportSourceKind::Terraform
                    } else {
                        ImportSourceKind::CloudFormation
                    }),
                    setup_metadata: Some(
                        serde_json::json!({ "setupReservation": { "releaseId": release_id } }),
                    ),
                    setup_target: platform.to_string(),
                    setup_fingerprint: "test".into(),
                    setup_fingerprint_version: 1,
                    deployment_token: None,
                    management_config: None,
                    input_values: Default::default(),
                },
            )
            .await
            .unwrap();
        let mut request = if platform == Platform::Azure {
            let mut request = azure_remote_management_import_request(
                "own-application",
                "eastus",
                "management",
                "00000000-0000-0000-0000-000000000123",
                "00000000-0000-0000-0000-000000000456",
            );
            request.resources.extend([
                ImportedResource {
                    id: "enable-storage".into(),
                    resource_type: alien_core::ServiceActivation::RESOURCE_TYPE,
                    import_data: serde_json::json!({
                        "subscriptionId": "00000000-0000-0000-0000-000000000123",
                        "providerNamespace": "Microsoft.Storage", "registered": false
                    }),
                },
                ImportedResource {
                    id: "default-resource-group".into(),
                    resource_type: alien_core::AzureResourceGroup::RESOURCE_TYPE,
                    import_data: serde_json::json!({
                        "subscriptionId": "00000000-0000-0000-0000-000000000123",
                        "resourceGroup": "own-application-rg", "location": "eastus"
                    }),
                },
                ImportedResource {
                    id: "execution-sa".into(),
                    resource_type: ServiceAccount::RESOURCE_TYPE,
                    import_data: serde_json::json!({
                        "subscriptionId": "00000000-0000-0000-0000-000000000123",
                        "resourceGroup": "own-application-rg",
                        "identityId": "/subscriptions/00000000-0000-0000-0000-000000000123/resourceGroups/own-application-rg/providers/Microsoft.ManagedIdentity/userAssignedIdentities/execution-sa",
                        "principalId": "00000000-0000-0000-0000-000000000003",
                        "clientId": "00000000-0000-0000-0000-000000000004",
                        "stackPermissionsApplied": true
                    }),
                },
                ImportedResource {
                    id: "access".into(),
                    resource_type: alien_core::RemoteBindings::RESOURCE_TYPE,
                    import_data: serde_json::json!({
                        "tenantId": "00000000-0000-0000-0000-000000000456",
                        "identityId": "/subscriptions/00000000-0000-0000-0000-000000000123/resourceGroups/own-application-rg/providers/Microsoft.ManagedIdentity/userAssignedIdentities/access",
                        "principalId": "00000000-0000-0000-0000-000000000005",
                        "clientId": "00000000-0000-0000-0000-000000000006"
                    }),
                },
            ]);
            request
        } else {
            aws_remote_management_import_request(
                "own-application",
                "us-east-1",
                "management",
                "123456789012",
            )
        };
        request.stack_settings.setup_management = alien_core::SetupManagement::Automatic;
        let (status, body) = post_import(&fixture, Some(&fixture.dg_token), &request).await;
        if !approved {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body:#}");
            continue;
        }
        assert_eq!(status, StatusCode::OK, "{body:#}");
        let installed = fixture
            .deployment_store
            .get_deployment(&alien_manager::auth::Subject::system(), &reserved.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(installed.status, "initial-setup");
        let metadata = installed.runtime_metadata.unwrap();
        assert!(metadata.automatic_setup);
        assert_eq!(
            metadata.initial_setup_authority,
            alien_core::InitialSetupAuthority::DirectSetup
        );
        assert!(metadata
            .prepared_stack
            .as_ref()
            .unwrap()
            .resources
            .contains_key("archive"));
        let state = installed.stack_state.unwrap();
        assert!(state.resources.contains_key("management"));
        if platform == Platform::Azure {
            assert_eq!(
                state.resources["execution-sa"].status,
                ResourceStatus::Provisioning
            );
            assert_eq!(state.resources["access"].status, ResourceStatus::Running);
        }
        assert!(
            !state.resources.contains_key("archive"),
            "Application infrastructure must be created after registration using installed access"
        );

        // A later package registration reports only setup scaffolding. It must
        // retain application controller state, even for Frozen resources and
        // resources that a subsequent release is still deleting.
        let installed_digest = metadata
            .prepared_stack
            .as_ref()
            .unwrap()
            .setup_update_digest();
        let mut running_state = state;
        let archive_config = stack_with_storage("archive")
            .resources
            .get("archive")
            .unwrap()
            .config
            .clone();
        let mut archive = StackResourceState::new_pending(
            Storage::RESOURCE_TYPE.into(),
            archive_config,
            Some(ResourceLifecycle::Frozen),
            vec![],
        );
        archive.status = ResourceStatus::Running;
        archive.internal_state = Some(serde_json::json!({ "installed": true }));
        running_state
            .resources
            .insert("archive".into(), archive.clone());
        let mut retiring = archive.clone();
        retiring.config = stack_with_storage("retiring")
            .resources
            .get("retiring")
            .unwrap()
            .config
            .clone();
        retiring.status = ResourceStatus::Deleting;
        running_state
            .resources
            .insert("retiring".into(), retiring.clone());
        fixture
            .deployment_store
            .reconcile(
                &alien_manager::auth::Subject::system(),
                ReconcileData {
                    deployment_id: reserved.id.clone(),
                    session: "test-reconcile".into(),
                    execution_claim: None,
                    state: DeploymentState {
                        status: DeploymentStatus::Running,
                        platform,
                        current_release: Some(ReleaseInfo {
                            release_id: fixture.release_id.clone(),
                            version: None,
                            description: None,
                            stack: source_stack.clone(),
                            signed: None,
                            signer_lists: Vec::new(),
                        }),
                        target_release: None,
                        stack_state: Some(running_state),
                        error: None,
                        environment_info: installed.environment_info,
                        runtime_metadata: Some(metadata),
                        retry_requested: false,
                        protocol_version: installed.deployment_protocol_version,
                    },
                    update_heartbeat: false,
                    suggested_delay_ms: None,
                    heartbeats: vec![],
                    observed_inventory_batches: vec![],
                    capabilities: vec![],
                    operator_version: None,
                    operations_report: None,
                },
            )
            .await
            .unwrap();
        let mut updated_source = source_stack.clone();
        let mut update_config = alien_core::DeploymentConfig::builder()
            .stack_settings(request.stack_settings.clone())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(alien_core::ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();
        update_config.management_config = request.management_config.clone();
        let update_client = alien_core::ClientConfig::Local {
            state_directory: "/unused".into(),
        };
        if platform == Platform::Azure {
            let mut updated_stack = source_stack.clone();
            updated_stack
                .resources
                .get_mut("execution-sa")
                .unwrap()
                .config = alien_core::Resource::new(
                ServiceAccount::new("execution-sa".into())
                    .stack_permission_set(
                        alien_permissions::get_permission_set("queue/data-write")
                            .unwrap()
                            .clone(),
                    )
                    .build(),
            );
            updated_source = updated_stack.clone();
            let before_import = fixture
                .deployment_store
                .get_deployment(&alien_manager::auth::Subject::system(), &reserved.id)
                .await
                .unwrap()
                .unwrap();
            let error = alien_deployment::prepare_direct_setup_update(
                updated_stack.clone(),
                before_import.stack_state.as_ref().unwrap(),
                &update_config,
                &update_client,
                before_import.runtime_metadata.as_ref().unwrap(),
            )
            .await
            .expect_err("automatic updates must stop before changing an installed identity");
            assert!(
                error.to_string().contains("Azure setup must apply"),
                "{error}"
            );
            let release = fixture
                .state
                .release_store
                .create_release(
                    &alien_manager::auth::Subject::system(),
                    CreateReleaseParams {
                        project_id: "default".into(),
                        stacks: HashMap::from([(platform, updated_stack)]),
                        git_commit_sha: None,
                        git_commit_ref: None,
                        git_commit_message: None,
                        signed_stacks: Default::default(),
                        setup_templates: Default::default(),
                    },
                )
                .await
                .unwrap();
            request.release_id = Some(release.id);
        }
        request.setup_fingerprint = "updated-test".into();
        let (status, body) = post_import(&fixture, Some(&fixture.dg_token), &request).await;
        assert_eq!(status, StatusCode::OK, "{body:#}");
        let reimported = fixture
            .deployment_store
            .get_deployment(&alien_manager::auth::Subject::system(), &reserved.id)
            .await
            .unwrap()
            .unwrap();
        let metadata = reimported.runtime_metadata.unwrap();
        if platform == Platform::Azure {
            let authorization = metadata
                .setup_update_authorization
                .as_ref()
                .expect("Azure setup must authorize the imported identity changes");
            assert_eq!(
                authorization.baseline_frozen_digest,
                alien_permissions::generators::azure_setup_owned::azure_setup_update_digest(
                    metadata.prepared_stack.as_ref().unwrap()
                )
                .unwrap()
            );
            assert_ne!(
                authorization.target_frozen_digest,
                authorization.baseline_frozen_digest
            );
            assert_eq!(Some(&authorization.release_id), request.release_id.as_ref());
            assert_eq!(authorization.setup_fingerprint, request.setup_fingerprint);
            assert_eq!(
                metadata
                    .prepared_stack
                    .as_ref()
                    .unwrap()
                    .setup_update_digest(),
                installed_digest
            );
            let resumed = alien_deployment::prepare_direct_setup_update(
                updated_source,
                reimported.stack_state.as_ref().unwrap(),
                &update_config,
                &update_client,
                &metadata,
            )
            .await
            .expect("registration must unblock the same automatic update");
            assert!(resumed.setup_update_authorization.is_none());
            assert_eq!(
                resumed.prepared_stack.unwrap().resources["execution-sa"].config,
                reimported.stack_state.as_ref().unwrap().resources["execution-sa"].config
            );
        } else {
            assert!(metadata.setup_update_authorization.is_none());
        }
        let reimported = reimported.stack_state.unwrap();
        assert_eq!(
            reimported.resources["archive"].status,
            ResourceStatus::Running
        );
        assert_eq!(
            reimported.resources["archive"].internal_state,
            archive.internal_state
        );
        assert_eq!(
            reimported.resources["retiring"].status,
            ResourceStatus::Deleting
        );
    }
}

/// Match the pre-setup reservation used by generated GCP setup packages.
async fn reserve_gcp_import_fixture(fixture: &Fixture, body: &mut StackImportRequest) -> String {
    reserve_gcp_import_fixture_with_protocol(
        fixture,
        body,
        alien_core::GCP_FEDERATION_DEPLOYMENT_PROTOCOL_VERSION,
    )
    .await
}

async fn reserve_gcp_import_fixture_with_protocol(
    fixture: &Fixture,
    body: &mut StackImportRequest,
    protocol: u32,
) -> String {
    let reserved = fixture
        .deployment_store
        .create_with_state(
            &alien_manager::auth::Subject::system(),
            CreateImportedDeploymentParams {
                name: body.deployment_name.clone(),
                deployment_group_id: fixture.deployment_group_id.clone(),
                platform: body.platform,
                deployment_protocol_version: protocol,
                base_platform: body.base_platform,
                stack_settings: body.stack_settings.clone(),
                stack_state: StackState::new(body.platform),
                environment_info: None,
                runtime_metadata: RuntimeMetadata::default(),
                status: "pending".into(),
                current_release_id: None,
                desired_release_id: None,
                import_source: Some(ImportSourceKind::Terraform),
                setup_metadata: Some(
                    serde_json::json!({ "setupReservation": { "releaseId": fixture.release_id } }),
                ),
                setup_target: body.setup_target.clone(),
                setup_fingerprint: body.setup_fingerprint.clone(),
                setup_fingerprint_version: body.setup_fingerprint_version,
                deployment_token: None,
                management_config: body.management_config.clone(),
                input_values: body.input_values.clone(),
            },
        )
        .await
        .unwrap();
    let scope = alien_core::GcpFederationScope {
        deployment_id: reserved.id.clone(),
    };
    for resource in &mut body.resources {
        if resource.resource_type == RemoteStackManagement::RESOURCE_TYPE
            || resource.resource_type == alien_core::RemoteBindings::RESOURCE_TYPE
        {
            resource.import_data["federation"]["assertionAudience"] =
                serde_json::json!(scope.assertion_audience(&resource.resource_type).unwrap());
            resource.import_data["federation"]["poolId"] =
                serde_json::json!(scope.pool_id(&resource.resource_type).unwrap());
        }
    }
    reserved.id
}

#[path = "stack_import/protocol.rs"]
mod protocol;

#[path = "stack_import/reservation.rs"]
mod reservation;

#[path = "stack_import/hook_panics.rs"]
mod hook_panics;

#[path = "stack_import/daemon_room.rs"]
mod daemon_room;

#[tokio::test]
async fn import_preserves_answers_controlled_by_group_inputs() {
    for (required, enabled) in [(false, true), (true, true), (false, false), (true, false)] {
        let mut stack = stack_with_storage_and_generated_secret("assets");
        stack.inputs = serde_json::from_value(serde_json::json!([
            {"id":"endpoint", "kind":"string", "providedBy":["deployer"], "required":required,
             "label":"Endpoint", "description":"Service endpoint", "env":[{"name":"ENDPOINT"}],
             "when":{"input":"enabled","equals":true}},
            {"id":"enabled", "kind":"boolean", "providedBy":["developer","deployer"], "required":true,
             "label":"Enabled", "description":"Enable service"}
        ])).unwrap();
        let fixture = make_fixture_with_group_inputs(
            Platform::Aws,
            Some(stack.clone()),
            HashMap::from([("enabled".into(), serde_json::json!(enabled))]),
        )
        .await;
        let mut body = aws_s3_import_request(
            "conditional-import",
            "us-east-1",
            "assets",
            "example-imports",
        );
        body.input_values
            .insert("endpoint".into(), serde_json::json!("https://example.test"));
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
        assert_eq!(status, StatusCode::CREATED, "required={required}: {json:#}");
        let response: StackImportResponse = serde_json::from_value(json).unwrap();
        let deployment = fixture
            .deployment_store
            .get_deployment(
                &alien_manager::auth::Subject::system(),
                &response.deployment_id,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            deployment.input_values["enabled"],
            serde_json::json!(enabled)
        );
        if enabled {
            assert_eq!(
                deployment.input_values["endpoint"],
                serde_json::json!("https://example.test")
            );
        } else {
            assert!(!deployment.input_values.contains_key("endpoint"));
        }
        let env = alien_core::resolve_stack_input_environment_variables(
            &stack.inputs,
            &deployment.input_values,
            Platform::Aws,
        )
        .unwrap();
        assert_eq!(
            env.len(),
            usize::from(enabled),
            "the group controller must survive registration"
        );
        if enabled {
            assert_eq!(env[0].name, "ENDPOINT");
            assert_eq!(env[0].value, "https://example.test");
        }
    }
}

#[tokio::test]
async fn import_requires_only_deployer_answers_and_allows_deployment_token_replay() {
    for conditional in [false, true] {
        let mut stack = stack_with_storage_and_generated_secret("assets");
        stack.inputs = serde_json::from_value(serde_json::json!([
        {"id":"optionalUrl", "kind":"string", "providedBy":["deployer"], "required":false,
         "label":"URL", "description":"Optional URL", "validation":{"format":"url"}},
        {"id":"optionalItems", "kind":"stringList", "providedBy":["deployer"], "required":false,
         "label":"Items", "description":"Optional items", "validation":{"minItems":1}},
        {"id":"developerValue", "kind":"string", "providedBy":["developer"], "required":true,
         "label":"Developer value", "description":"Configured separately", "validation":{"minLength":3}},
        {"id":"developerSecret", "kind":"secret", "providedBy":["developer"], "required":true,
         "label":"Developer secret", "description":"Configured separately"},
        {"id":"endpoint", "kind":"string", "providedBy":["deployer"], "required":true,
         "label":"Endpoint", "description":"Service endpoint", "when":{"input":"enabled","equals":true}},
        {"id":"enabled", "kind":"boolean", "providedBy":["deployer"], "required":true,
         "label":"Enabled", "description":"Enable service", "default":{"type":"boolean","value":true}}
    ])).unwrap();
        if !conditional {
            for input in &mut stack.inputs {
                input.when = None;
            }
        }
        let fixture =
            make_fixture_with_group_inputs(Platform::Aws, Some(stack.clone()), HashMap::new())
                .await;
        let mut body = aws_s3_import_request(
            "developer-input-import",
            "us-east-1",
            "assets",
            "example-imports",
        );
        body.input_values
            .insert("optionalUrl".into(), serde_json::json!(""));
        body.input_values
            .insert("optionalItems".into(), serde_json::json!([]));
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
        assert!(json.to_string().contains("endpoint"), "{json:#}");
        body.input_values
            .insert("endpoint".into(), serde_json::json!("https://example.test"));
        body.input_values
            .insert("enabled".into(), serde_json::json!(true));
        body.input_values
            .insert("developerValue".into(), serde_json::json!("x"));
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
        assert!(json.to_string().contains("developerValue"), "{json:#}");
        body.input_values.remove("developerValue");
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
        assert_eq!(status, StatusCode::CREATED, "{json:#}");
        let response: StackImportResponse = serde_json::from_value(json).unwrap();
        let (status, json) =
            post_import(&fixture, response.deployment_token.as_deref(), &body).await;
        assert_eq!(status, StatusCode::OK, "{json:#}");
        let replay: StackImportResponse = serde_json::from_value(json).unwrap();
        assert_eq!(replay.deployment_id, response.deployment_id);
        let imported = fixture
            .deployment_store
            .get_deployment(
                &alien_manager::auth::Subject::system(),
                &response.deployment_id,
            )
            .await
            .unwrap()
            .unwrap();
        fixture
            .deployment_store
            .reconcile(
                &alien_manager::auth::Subject::system(),
                ReconcileData {
                    deployment_id: imported.id,
                    session: "test-reconcile".into(),
                    execution_claim: None,
                    state: DeploymentState {
                        status: DeploymentStatus::Running,
                        platform: imported.platform,
                        current_release: Some(ReleaseInfo {
                            release_id: fixture.release_id.clone(),
                            version: None,
                            description: None,
                            stack,
                            signed: None,
                            signer_lists: Vec::new(),
                        }),
                        target_release: None,
                        stack_state: imported.stack_state,
                        error: None,
                        environment_info: imported.environment_info,
                        runtime_metadata: imported.runtime_metadata,
                        retry_requested: false,
                        protocol_version: imported.deployment_protocol_version,
                    },
                    update_heartbeat: false,
                    suggested_delay_ms: None,
                    heartbeats: vec![],
                    observed_inventory_batches: vec![],
                    capabilities: vec![],
                    operator_version: None,
                    operations_report: None,
                },
            )
            .await
            .unwrap();
        body.input_values
            .insert("enabled".into(), serde_json::json!(true));
        body.input_values.remove("endpoint");
        let (status, json) =
            post_import(&fixture, response.deployment_token.as_deref(), &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
        assert!(json.to_string().contains("endpoint"), "{json:#}");
        let stored = fixture
            .deployment_store
            .get_deployment(
                &alien_manager::auth::Subject::system(),
                &response.deployment_id,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.input_values["endpoint"], "https://example.test");
    }
}

#[tokio::test]
async fn import_validates_developer_answers_controlled_by_group_inputs() {
    for required in [false, true] {
        let mut stack = stack_with_storage_and_generated_secret("assets");
        stack.inputs = serde_json::from_value(serde_json::json!([
            {"id":"endpoint", "kind":"string", "providedBy":["developer"], "required":required,
             "label":"Endpoint", "description":"Service endpoint", "validation":{"format":"url"},
             "when":{"input":"enabled","equals":true}},
            {"id":"enabled", "kind":"boolean", "providedBy":["developer"], "required":true,
             "label":"Enabled", "description":"Enable service"}
        ]))
        .unwrap();
        let fixture = make_fixture_with_group_inputs(
            Platform::Aws,
            Some(stack),
            HashMap::from([("enabled".into(), serde_json::json!(true))]),
        )
        .await;
        let mut body = aws_s3_import_request(
            "conditional-import",
            "us-east-1",
            "assets",
            "example-imports",
        );
        body.input_values
            .insert("endpoint".into(), serde_json::json!("invalid"));
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
        assert!(json.to_string().contains("endpoint"), "{json:#}");
        body.input_values
            .insert("endpoint".into(), serde_json::json!("https://example.test"));
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
        assert_eq!(status, StatusCode::CREATED, "required={required}: {json:#}");
        let response: StackImportResponse = serde_json::from_value(json).unwrap();
        let deployment = fixture
            .deployment_store
            .get_deployment(
                &alien_manager::auth::Subject::system(),
                &response.deployment_id,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            deployment.input_values["endpoint"],
            serde_json::json!("https://example.test")
        );
    }
}

#[tokio::test]
async fn older_template_reregistration_allows_new_required_inputs_but_validates_answers() {
    let mut stack = stack_with_storage_and_generated_secret("assets");
    stack.inputs.clear();
    let fixture = make_fixture(Some(stack.clone())).await;
    let mut body =
        aws_s3_import_request("older-template", "us-east-1", "assets", "example-imports");
    body.release_id = fixture.release_id.clone();
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let original: StackImportResponse = serde_json::from_value(json).unwrap();
    let imported = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &original.deployment_id,
        )
        .await
        .unwrap()
        .unwrap();
    fixture
        .deployment_store
        .reconcile(
            &alien_manager::auth::Subject::system(),
            ReconcileData {
                deployment_id: imported.id,
                session: "test-reconcile".into(),
                execution_claim: None,
                state: DeploymentState {
                    status: DeploymentStatus::Running,
                    platform: imported.platform,
                    current_release: Some(ReleaseInfo {
                        release_id: fixture.release_id.clone(),
                        version: None,
                        description: None,
                        stack: stack.clone(),
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    target_release: None,
                    stack_state: imported.stack_state,
                    error: None,
                    environment_info: imported.environment_info,
                    runtime_metadata: imported.runtime_metadata,
                    retry_requested: false,
                    protocol_version: imported.deployment_protocol_version,
                },
                update_heartbeat: false,
                suggested_delay_ms: None,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
                capabilities: vec![],
                operator_version: None,
                operations_report: None,
            },
        )
        .await
        .unwrap();

    stack.inputs = serde_json::from_value(serde_json::json!([
        {"id":"endpoint", "kind":"string", "providedBy":["deployer"], "required":true,
         "label":"Endpoint", "description":"Service endpoint", "validation":{"format":"url"}}
    ]))
    .unwrap();
    let release = fixture
        .state
        .release_store
        .create_release(
            &alien_manager::auth::Subject::system(),
            CreateReleaseParams {
                project_id: "default".into(),
                stacks: HashMap::from([(Platform::Aws, stack)]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap();
    body.release_id = Some(release.id);
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    let updated: StackImportResponse = serde_json::from_value(json).unwrap();
    assert_eq!(updated.deployment_id, original.deployment_id);

    body.input_values
        .insert("endpoint".into(), serde_json::json!("invalid"));
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
    assert!(json.to_string().contains("endpoint"), "{json:#}");
    body.input_values
        .insert("endpoint".into(), serde_json::json!(""));
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
    assert!(json.to_string().contains("endpoint"), "{json:#}");

    body.input_values.clear();
    body.deployment_name = "first-registration".into();
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
    assert!(json.to_string().contains("endpoint"), "{json:#}");

    let response = alien_manager::routes::deployments::router()
        .with_state(fixture.state.clone())
        .oneshot(Request::builder().method("POST").uri("/v1/deployments")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {}", fixture.dg_token))
            .body(Body::from(serde_json::to_vec(&serde_json::json!({
                "name":body.deployment_name, "platform":"aws", "setupHandoff":"await-registration",
                "setupMethod":"cloudformation", "pinnedReleaseId":body.release_id
            })).unwrap())).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
    assert!(json.to_string().contains("endpoint"), "{json:#}");
}

#[tokio::test]
async fn create_requires_deployer_answers_and_validates_present_developer_answers() {
    for (values, expected) in [
        (serde_json::json!({}), StatusCode::BAD_REQUEST),
        (
            serde_json::json!({"endpoint":"https://example.test"}),
            StatusCode::CREATED,
        ),
        (
            serde_json::json!({"endpoint":"https://example.test", "developerValue":"x"}),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let mut stack = stack_with_storage_and_generated_secret("assets");
        stack.inputs = serde_json::from_value(serde_json::json!([
            {"id":"developerValue", "kind":"string", "providedBy":["developer"], "required":true,
             "label":"Developer value", "description":"Configured separately", "validation":{"minLength":3}},
            {"id":"developerSecret", "kind":"secret", "providedBy":["developer"], "required":true,
             "label":"Developer secret", "description":"Configured separately"},
            {"id":"endpoint", "kind":"string", "providedBy":["deployer"], "required":true,
             "label":"Endpoint", "description":"Service endpoint", "validation":{"format":"url"}}
        ])).unwrap();
        let fixture = make_fixture(Some(stack)).await;
        let router = alien_manager::routes::deployments::router().with_state(fixture.state.clone());
        let request = Request::builder()
            .method("POST")
            .uri("/v1/deployments")
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                header::AUTHORIZATION,
                format!("Bearer {}", fixture.dg_token),
            )
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "name":"developer-create", "platform":"aws", "inputValues":values
                }))
                .unwrap(),
            ))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&bytes));
    }
}

/// A source stack with a Frozen zone whose extension imports it on `importers` only.
fn stack_with_zone(importers: serde_json::Value) -> Stack {
    serde_json::from_value(serde_json::json!({
        "id": "zone-app",
        "resources": { "zone": {
            "config": { "type": "acme/dns-zone", "id": "zone", "domain": "internal.acme.dev" },
            "lifecycle": "frozen", "dependencies": []
        } },
        "permissions": { "profiles": {}, "management": "auto" },
        "extensions": [{
            "name": "acme", "version": "1.0.0", "digest": "sha256:0",
            "resourceTypes": { "acme/dns-zone": {
                "lifecycles": ["frozen"], "holdsData": false,
                "setup": { "cloudformation": [], "terraform": ["aws", "gcp"], "helm": ["kubernetes"], "importers": importers },
                "controllerPlatforms": [], "permissionSets": [],
                "link": { "permissionSets": [] },
                "schemas": { "config": {}, "outputs": {} }
            } }
        }]
    }))
    .unwrap()
}

/// An eks setup imports a zone that can only be Frozen with its AWS importer. One whose extension
/// has none is refused at the import's preflights, which know the cluster runs in AWS, though the
/// zone would run on gke or on a cluster in no cloud. With the importer, the preflights pass and
/// the import goes on to ask for the zone among the setup's resources.
#[tokio::test]
async fn an_eks_import_of_a_custom_zone_needs_its_aws_importer() {
    let mut outcomes = Vec::new();
    for importers in [serde_json::json!(["gcp"]), serde_json::json!(["aws"])] {
        let fixture =
            make_fixture_for_platform(Platform::Kubernetes, Some(stack_with_zone(importers))).await;
        let body = eks_cluster_import_request("acme-k8s", "us-east-1");
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body = {json:#}");
        outcomes.push(json["message"].as_str().unwrap_or_default().to_string());
    }
    assert!(
        outcomes[0].contains("Source stack failed setup import preflights"),
        "{outcomes:?}"
    );
    assert!(
        outcomes[1].contains("Setup registration is missing setup-owned resources: zone"),
        "{outcomes:?}"
    );
}

// ---------------------------------------------------------------------------
// Protected setups registering without a release id
// ---------------------------------------------------------------------------

/// A release for `stack` on AWS, signed for `channel` when given.
async fn seed_release(fixture: &Fixture, stack: &Stack, channel: Option<&str>) -> String {
    let signed_stacks = match channel {
        None => HashMap::new(),
        Some(channel) => {
            let key = alien_signing::SecretKey::from_secret_bytes(&[5; 32]).unwrap();
            let body = alien_core::release_statement::release_body(
                Platform::Aws,
                stack,
                &alien_core::release_statement::ReleaseOptions {
                    channel: channel.to_string(),
                    ..Default::default()
                },
            )
            .unwrap();
            let envelope = alien_signing::Envelope {
                kind: alien_signing::Kind::Release.as_str().to_string(),
                project: "default".to_string(),
                install: None,
                sequence: 1,
                not_after: None,
                signer_list_version: 1,
                body,
            };
            let signed = alien_signing::SignedStatement::new(&envelope.to_payload().unwrap())
                .sign_with("ci", &key)
                .unwrap();
            HashMap::from([(Platform::Aws, signed)])
        }
    };
    let id = fixture
        .state
        .release_store
        .create_release(
            &alien_manager::auth::Subject::system(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(Platform::Aws, stack.clone())]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks,
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap()
        .id;
    // Releases order by creation time.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    id
}

/// An import of the protected setup rendered from `stack`, for `channel`, naming no release.
fn protected_import_request(stack: &Stack, channel: &str) -> StackImportRequest {
    let (setup_fingerprint, setup_fingerprint_version) =
        alien_cli_common::setup_fingerprint::setup_fingerprint(
            &serde_json::to_value(stack).unwrap(),
            "aws",
        );
    let mut body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    body.source_kind = Some(ImportSourceKind::Terraform);
    body.setup_fingerprint = setup_fingerprint;
    body.setup_fingerprint_version = setup_fingerprint_version;
    body.stack_settings.signing = Some(alien_core::StackSigning {
        fingerprint: format!("SHA256:{}", "9f".repeat(32)),
        channel: channel.to_string(),
    });
    body
}

async fn desired_release(fixture: &Fixture, json: serde_json::Value) -> Option<String> {
    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();
    fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist")
        .desired_release_id
}

/// Newest first: an unsigned release, one signed for another channel, one for another stack;
/// the oldest is the one signed for `production` from this stack.
async fn releases_around_the_protected_one(fixture: &Fixture, stack: &Stack) -> String {
    let protected = seed_release(fixture, stack, Some("production")).await;
    seed_release(fixture, &stack_with_storage("uploads"), Some("production")).await;
    seed_release(fixture, stack, Some("beta")).await;
    seed_release(fixture, stack, None).await;
    protected
}

#[tokio::test]
async fn a_protected_setup_without_a_release_installs_the_release_signed_for_it() {
    let fixture = make_fixture(None).await;
    let stack = stack_with_storage("assets");
    let protected = releases_around_the_protected_one(&fixture, &stack).await;

    let (status, json) = post_import(
        &fixture,
        Some(&fixture.dg_token),
        &protected_import_request(&stack, "production"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    assert_eq!(desired_release(&fixture, json).await, Some(protected));
}

#[tokio::test]
async fn a_protected_setup_no_release_was_signed_for_is_refused() {
    let fixture = make_fixture(None).await;
    let stack = stack_with_storage("assets");
    releases_around_the_protected_one(&fixture, &stack).await;

    let (status, json) = post_import(
        &fixture,
        Some(&fixture.dg_token),
        &protected_import_request(&stack, "staging"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "body = {json:#}");
    assert_eq!(json["code"], "PROTECTED_SETUP_RELEASE_NOT_FOUND");
    let message = json["message"].as_str().unwrap();
    assert!(
        message.contains("aws") && message.contains("'staging'"),
        "{message}"
    );
}

#[tokio::test]
async fn an_unprotected_setup_without_a_release_still_installs_the_latest() {
    let fixture = make_fixture(None).await;
    let stack = stack_with_storage("assets");
    releases_around_the_protected_one(&fixture, &stack).await;
    let latest = seed_release(&fixture, &stack, None).await;

    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    assert_eq!(desired_release(&fixture, json).await, Some(latest));
}

async fn post_config_statement(
    fixture: &Fixture,
    token: &str,
    deployment_id: &str,
    statement: &alien_signing::SignedStatement,
) -> StatusCode {
    let router = alien_manager::routes::signing::router().with_state(fixture.state.clone());
    let request = Request::builder()
        .method("POST")
        .uri(format!("/v1/deployments/{deployment_id}/config-statements"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(
            serde_json::to_vec(&serde_json::json!({ "statement": statement })).unwrap(),
        ))
        .unwrap();
    router.oneshot(request).await.unwrap().status()
}

/// Config decides what runs in the install, so only a caller who can publish
/// releases for the project may store it. The deployment's own token and its
/// group token must not.
#[tokio::test]
async fn only_a_project_publisher_stores_a_config_statement() {
    let mut fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    with_signing_store(&mut fixture);
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();
    let deployment = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .expect("deployment must persist");

    let statement = alien_signing::SignedStatement::new(
        &alien_signing::Envelope {
            kind: alien_signing::Kind::Config.as_str().to_string(),
            project: deployment.project_id.clone(),
            install: Some("inst_0123456789abcdef".to_string()),
            sequence: 1,
            not_after: None,
            signer_list_version: 1,
            body: alien_signing::ConfigBody::default(),
        }
        .to_payload()
        .unwrap(),
    );

    let deployment_token = deployment
        .deployment_token
        .clone()
        .expect("deployment token");
    for (who, token) in [
        ("deployment token", deployment_token.as_str()),
        ("group token", fixture.dg_token.as_str()),
    ] {
        assert_eq!(
            post_config_statement(&fixture, token, &deployment.id, &statement).await,
            StatusCode::FORBIDDEN,
            "{who}"
        );
    }
    assert_eq!(
        post_config_statement(&fixture, &fixture.admin_token, &deployment.id, &statement).await,
        StatusCode::CREATED
    );
}

// ---------------------------------------------------------------------------
// Short-lived setup key for reruns by the group's install credential
// ---------------------------------------------------------------------------

/// Imports once with the group's install credential, optionally enrolls the
/// deployment's Operator, and wires the standalone identity verifier into the
/// router state. Returns the deployment id.
async fn imported_with_identity(fixture: &mut Fixture, enroll_operator: bool) -> String {
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let first: StackImportResponse = serde_json::from_value(json).unwrap();
    assert!(first.deployment_token_expires_at.is_none());

    let identity_store = Arc::new(
        alien_manager::stores::sqlite::SqliteRuntimeIdentityStore::new(fixture.db.clone()),
    );
    if enroll_operator {
        let (code, _) = identity_store
            .issue_enrollment_code(&first.deployment_id, chrono::Utc::now())
            .await
            .unwrap();
        let key_hash = format!("{:x}", Sha256::digest(b"ax_day_v1_operator"));
        identity_store
            .enroll(&code, &key_hash, chrono::Utc::now())
            .await
            .unwrap()
            .expect("the operator enrolls");
        // The first rollout of the enrolled Operator revokes the install key.
        for token in fixture.token_store.list_tokens().await.unwrap() {
            if token.token_type == TokenType::Deployment
                && token.deployment_id.as_deref() == Some(first.deployment_id.as_str())
            {
                fixture.token_store.delete_token(&token.id).await.unwrap();
            }
        }
    }
    let verifier = alien_manager::auth::standalone_identity::StandaloneRuntimeIdentity::new(
        identity_store,
        fixture.deployment_store.clone(),
        fixture.state.credential_resolver.clone(),
    )
    .unwrap()
    .with_token_store(fixture.token_store.clone());
    fixture.state.runtime_identity = Some(Arc::new(verifier));
    first.deployment_id
}

fn opt_in(mut body: StackImportRequest) -> StackImportRequest {
    body.accepts_short_lived_deployment_token = true;
    body
}

async fn setup_key_is_live(fixture: &Fixture, key: &str) -> bool {
    fixture
        .token_store
        .validate_token(&format!("{:x}", Sha256::digest(key.as_bytes())))
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn an_opt_in_rerun_after_enrollment_mints_one_short_lived_key() {
    let mut fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let deployment_id = imported_with_identity(&mut fixture, true).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &opt_in(body)).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    let response: StackImportResponse = serde_json::from_value(json).unwrap();
    assert_eq!(response.deployment_id, deployment_id);
    let key = response.deployment_token.expect("a short-lived key");
    let lifetime = response.deployment_token_expires_at.expect("an expiry") - chrono::Utc::now();
    assert!(lifetime > chrono::Duration::minutes(14) && lifetime <= chrono::Duration::minutes(15));
    assert!(setup_key_is_live(&fixture, &key).await);

    // A second opt-in rerun replaces it: at most one key is live.
    let again = opt_in(aws_s3_import_request(
        "acme-prod",
        "us-east-1",
        "assets",
        "acme-imports",
    ));
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &again).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    let second: StackImportResponse = serde_json::from_value(json).unwrap();
    assert!(!setup_key_is_live(&fixture, &key).await);
    assert!(setup_key_is_live(&fixture, &second.deployment_token.unwrap()).await);
}

#[tokio::test]
async fn a_rerun_without_the_flag_mints_nothing_and_has_no_token() {
    let mut fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    imported_with_identity(&mut fixture, true).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    let response: StackImportResponse = serde_json::from_value(json).unwrap();
    assert!(response.deployment_token_expires_at.is_none());
    // What it always got, never a new setup key.
    assert!(response
        .deployment_token
        .is_none_or(|key| !key.starts_with("ax_setup_")));
}

#[tokio::test]
async fn another_groups_install_credential_mints_nothing() {
    let mut fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    imported_with_identity(&mut fixture, true).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (_, json) = post_import(&fixture, Some(&fixture.dg_token), &opt_in(body.clone())).await;
    let minted: StackImportResponse = serde_json::from_value(json).unwrap();
    let key = minted.deployment_token.unwrap();

    let other_group = fixture
        .deployment_store
        .create_deployment_group(
            &alien_manager::auth::Subject::system(),
            CreateDeploymentGroupParams {
                name: "other-group".to_string(),
                max_deployments: 100,
                setup: DeploymentGroupSetup::default(),
            },
        )
        .await
        .unwrap();
    let other_token = mint_token(
        &fixture.token_store,
        TokenType::DeploymentGroup,
        "ax_dg_",
        Some(other_group.id),
        None,
    )
    .await;
    let (_, json) = post_import(&fixture, Some(&other_token), &opt_in(body)).await;
    // Whatever the other group's import does for itself, it is not handed a
    // key for the first group's deployment, and the live key is untouched.
    let other: StackImportResponse = serde_json::from_value(json)
        .unwrap_or_else(|_| panic!("the other group imports its own deployment"));
    assert_ne!(other.deployment_id, minted.deployment_id);
    assert!(other.deployment_token_expires_at.is_none());
    assert!(setup_key_is_live(&fixture, &key).await);
}

#[tokio::test]
async fn an_operator_with_no_key_mints_nothing() {
    let mut fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    imported_with_identity(&mut fixture, false).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &opt_in(body)).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    let response: StackImportResponse = serde_json::from_value(json).unwrap();
    assert!(response.deployment_token_expires_at.is_none());
}

#[tokio::test]
async fn an_opt_in_without_an_identity_verifier_gets_the_response_it_always_got() {
    // A manager with no runtime identity (nothing enrolls) cannot mint; the
    // opt-in is ignored and the import answers as before.
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &opt_in(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let response: StackImportResponse = serde_json::from_value(json).unwrap();
    assert!(response.deployment_token_expires_at.is_none());
    let key = response
        .deployment_token
        .expect("the install key, as before");
    assert!(!key.starts_with("ax_setup_"));
}

#[tokio::test]
async fn a_deployment_key_caller_that_opts_in_is_not_handed_a_setup_key() {
    let mut fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let deployment_id = imported_with_identity(&mut fixture, true).await;
    // A deployment-scoped key (not the group's install key) asks for one.
    let deployment_key = mint_token(
        &fixture.token_store,
        TokenType::Deployment,
        "ax_dep_",
        None,
        Some(deployment_id.clone()),
    )
    .await;
    let body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (_, json) = post_import(&fixture, Some(&deployment_key), &opt_in(body)).await;
    if let Ok(response) = serde_json::from_value::<StackImportResponse>(json) {
        assert!(response.deployment_token_expires_at.is_none());
    }
}

/// The create-new network as the verified CloudFormation template delivers it for two availability
/// zones: registration text built with `Fn::Join`, one entry per real zone. A masked element would
/// arrive as a literal `null` there and be refused (`invalid type: null, expected a string`), so the
/// template must select the whole list for the zone count.
#[tokio::test]
async fn verified_template_network_with_two_zones_imports() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let mut body = serde_json::to_value(aws_create_new_network_import_request(
        ["subnet-pub-a", "subnet-pub-b"],
        ["subnet-priv-a", "subnet-priv-b"],
    ))
    .unwrap();
    let delivered: serde_json::Value = serde_json::from_str(
        r#"{"vpcId":"vpc-0123456789abcdef0","cidrBlock":"10.42.0.0/16","internetGatewayId":"igw-0123456789abcdef0","natGatewayId":"nat-0123456789abcdef0","eipAllocationId":"eipalloc-0123456789abcdef0","egressPublicIps":["203.0.113.10"],"publicSubnetIds":["subnet-pub-a","subnet-pub-b"],"privateSubnetIds":["subnet-priv-a","subnet-priv-b"],"publicRouteTableId":"rtb-public","privateRouteTableId":"rtb-private","securityGroupId":"sg-0123456789abcdef0","availabilityZones":["eu-west-1a","eu-west-1b"],"isByoVpc":false}"#,
    )
    .unwrap();
    let resources = body["resources"].as_array_mut().unwrap();
    let network = resources
        .iter_mut()
        .find(|r| r["id"] == "default-network")
        .unwrap();
    network["importData"] = delivered;
    let (status, json) = post_import_json(&fixture, Some(&fixture.dg_token), body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
}

/// What the Operator's chart configuration does with the cluster settings the manager rendered
/// (`configmap_tpl` in alien-helm): the namespace is always the Helm release's, and a missing
/// ownership reads as external.
fn operator_stack_settings(registered: &StackSettings, release_namespace: &str) -> StackSettings {
    let mut settings = registered.clone();
    let kubernetes = settings
        .kubernetes
        .get_or_insert(alien_core::KubernetesSettings {
            cluster: None,
            exposure: None,
        });
    let cluster = kubernetes
        .cluster
        .get_or_insert(alien_core::KubernetesClusterSettings {
            ownership: KubernetesClusterOwnership::External,
            namespace: None,
            cloud: None,
        });
    cluster.namespace = Some(release_namespace.to_string());
    settings
}

/// A Terraform setup onto an existing cluster, in a namespace of the installer's choosing:
/// the module registers `kubernetes.cluster.ownership` only, and the imported `kubernetes`
/// resource carries the namespace. The Operator's first step is an update of the release the
/// manager delivers; it must accept what setup installed.
#[tokio::test]
async fn existing_cluster_import_then_the_operators_first_update_is_accepted() {
    let fixture =
        make_fixture_for_platform(Platform::Kubernetes, Some(stack_with_worker("worker"))).await;
    let mut body = eks_cluster_import_request("acme-k8s", "us-east-1");
    body.stack_settings.kubernetes = Some(alien_core::KubernetesSettings {
        cluster: Some(alien_core::KubernetesClusterSettings {
            ownership: KubernetesClusterOwnership::Existing,
            namespace: None,
            cloud: None,
        }),
        exposure: None,
    });
    body.resources
        .retain(|resource| resource.id != "default-network");
    for resource in &mut body.resources {
        if resource.id == "kubernetes" {
            resource.import_data = serde_json::to_value(KubernetesClusterImportData {
                provider: KubernetesClusterProvider::Eks,
                ownership: KubernetesClusterOwnership::Existing,
                namespace: "alien-e2e".to_string(),
                cluster_name: Some("alien-e2e".to_string()),
                cluster_id: None,
                cloud_metadata_ready: Some(true),
                azure_application_gateway_for_containers: None,
            })
            .unwrap();
        }
    }
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {:#}", json);
    let parsed: StackImportResponse = serde_json::from_value(json).unwrap();
    let persisted = fixture
        .deployment_store
        .get_deployment(
            &alien_manager::auth::Subject::system(),
            &parsed.deployment_id,
        )
        .await
        .unwrap()
        .unwrap();
    let installed = persisted
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.prepared_stack.as_ref())
        .expect("prepared stack")
        .clone();
    let installed_cluster = installed
        .resources
        .get("kubernetes")
        .unwrap()
        .config
        .downcast_ref::<KubernetesCluster>()
        .unwrap()
        .clone();

    let config = alien_core::DeploymentConfig::builder()
        .stack_settings(operator_stack_settings(
            &persisted.stack_settings.clone().unwrap(),
            "alien-e2e",
        ))
        .base_platform(Platform::Aws)
        .maybe_management_config(body.management_config.clone())
        .external_bindings(Default::default())
        .environment_variables(alien_core::EnvironmentVariablesSnapshot {
            variables: vec![],
            hash: String::new(),
            created_at: String::new(),
        })
        .allow_frozen_changes(false)
        .build();
    let result = alien_preflights::runner::PreflightRunner::new()
        .run_deployment_time_preflights(
            stack_with_worker("worker"),
            persisted.stack_state.as_ref().unwrap(),
            &config,
            &alien_core::ClientConfig::Test,
            Some(&installed),
            None,
            None,
        )
        .await;
    result.expect("the Operator's first update passes the compatibility checks");

    // A genuine change to the setup-owned cluster is still refused.
    let mut changed = config.clone();
    changed
        .stack_settings
        .kubernetes
        .as_mut()
        .and_then(|kubernetes| kubernetes.cluster.as_mut())
        .unwrap()
        .cloud = Some(alien_core::KubernetesCloudReference {
        cluster_name: Some("another-cluster".to_string()),
        ..Default::default()
    });
    let refused = alien_preflights::runner::PreflightRunner::new()
        .run_deployment_time_preflights(
            stack_with_worker("worker"),
            persisted.stack_state.as_ref().unwrap(),
            &changed,
            &alien_core::ClientConfig::Test,
            Some(&installed),
            None,
            None,
        )
        .await
        .expect_err("a changed cluster reference needs setup");
    assert!(format!("{refused:?}").contains("'kubernetes' was modified"));
}

#[tokio::test]
async fn existing_cluster_import_with_unreadable_cluster_data_is_refused() {
    let fixture =
        make_fixture_for_platform(Platform::Kubernetes, Some(stack_with_worker("worker"))).await;
    let mut body = eks_cluster_import_request("acme-k8s", "us-east-1");
    body.stack_settings.kubernetes = Some(alien_core::KubernetesSettings {
        cluster: Some(alien_core::KubernetesClusterSettings {
            ownership: KubernetesClusterOwnership::Existing,
            namespace: None,
            cloud: None,
        }),
        exposure: None,
    });
    for resource in &mut body.resources {
        if resource.id == "kubernetes" {
            resource.import_data = serde_json::json!({ "namespace": 7 });
        }
    }
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {:#}", json);
}

// --- endpoint source ranges ---

fn with_ranges(mut body: StackImportRequest, ranges: &[&str]) -> StackImportRequest {
    body.stack_settings.endpoint_source_ranges = ranges.iter().map(|r| r.to_string()).collect();
    body
}

async fn stored_ranges(fixture: &Fixture, deployment_id: &str) -> Vec<String> {
    fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), deployment_id)
        .await
        .unwrap()
        .expect("deployment must persist")
        .stack_settings
        .expect("settings")
        .endpoint_source_ranges
}

async fn settle_to_running(fixture: &Fixture, deployment_id: &str) {
    let imported = fixture
        .deployment_store
        .get_deployment(&alien_manager::auth::Subject::system(), deployment_id)
        .await
        .unwrap()
        .expect("deployment must persist");
    fixture
        .deployment_store
        .reconcile(
            &alien_manager::auth::Subject::system(),
            ReconcileData {
                deployment_id: imported.id,
                session: "test-reconcile".to_string(),
                execution_claim: None,
                state: DeploymentState {
                    status: DeploymentStatus::Running,
                    platform: imported.platform,
                    current_release: Some(ReleaseInfo {
                        release_id: fixture.release_id.clone(),
                        version: None,
                        description: None,
                        stack: stack_with_storage("assets"),
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    target_release: None,
                    stack_state: imported.stack_state,
                    error: None,
                    environment_info: imported.environment_info,
                    runtime_metadata: imported.runtime_metadata,
                    retry_requested: false,
                    protocol_version: imported.deployment_protocol_version,
                },
                update_heartbeat: false,
                suggested_delay_ms: None,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
                capabilities: vec![],
                operator_version: None,
                operations_report: None,
            },
        )
        .await
        .expect("deployment should reach a stable state before re-import");
}

#[tokio::test]
async fn re_import_keeps_the_saved_endpoint_source_ranges() {
    let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    let body = with_ranges(
        aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports"),
        &["203.0.113.0/24", "2001:db8::/32"],
    );
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    let saved = vec!["203.0.113.0/24".to_string(), "2001:db8::/32".to_string()];
    assert_eq!(stored_ranges(&fixture, &id).await, saved);

    // Setup does not know the list: it omits the field. A changed resource
    // forces a real write.
    settle_to_running(&fixture, &id).await;
    let mut omitting = with_ranges(body.clone(), &[]);
    omitting.resources[0].import_data = serde_json::to_value(AwsStorageImportData {
        bucket_name: "acme-imports-v2".to_string(),
        bucket_arn: "arn:aws:s3:::acme-imports-v2".to_string(),
    })
    .unwrap();
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &omitting).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let response: StackImportResponse = serde_json::from_value(json).unwrap();
    assert_eq!(response.stack_settings.endpoint_source_ranges, saved);
    assert_eq!(stored_ranges(&fixture, &id).await, saved);

    // An unchanged import also keeps it.
    settle_to_running(&fixture, &id).await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &omitting).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    assert_eq!(stored_ranges(&fixture, &id).await, saved);
}

#[tokio::test]
async fn import_refuses_invalid_endpoint_source_ranges() {
    let too_many: Vec<String> = (0..26).map(|i| format!("10.0.{i}.0/24")).collect();
    let too_many: Vec<&str> = too_many.iter().map(String::as_str).collect();
    for (ranges, private, expected) in [
        (vec!["not-a-cidr"], false, "not-a-cidr"),
        (vec!["10.0.0.1/24"], false, "10.0.0.1/24"),
        (vec!["10.0.0.0/24", "10.0.0.0/24"], false, "10.0.0.0/24"),
        (too_many, false, "25"),
        (vec!["10.0.0.0/24"], true, "10.0.0.0/24"),
    ] {
        let fixture = make_fixture(Some(stack_with_storage("assets"))).await;
        let mut body = with_ranges(
            aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports"),
            &ranges,
        );
        if private {
            body.stack_settings.endpoint_access = alien_core::EndpointAccess::Private;
        }
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{ranges:?}: {json:#}");
        assert!(json.to_string().contains(expected), "{ranges:?}: {json:#}");
    }
}

#[tokio::test]
async fn import_refuses_endpoint_source_ranges_the_manager_cannot_enforce() {
    let mut fixture = make_fixture(Some(stack_with_storage("assets"))).await;
    // A store that does not declare enforcement, as in an embedder without the controllers.
    fixture.state.deployment_store = Arc::new(SqliteDeploymentStore::new(fixture.db.clone()));
    let body = with_ranges(
        aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports"),
        &["203.0.113.0/24"],
    );
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body = {json:#}");
    assert!(json.to_string().contains("does not enforce"), "{json:#}");
}

/// CloudFormation can send C's registration again after the one that already returned the
/// deployment (the 200 was lost). It never gets a 4xx: it waits while the deployment reconciles
/// and is accepted unchanged once it settled.
#[tokio::test]
async fn a_rollback_registered_twice_is_never_refused() {
    let (fixture, deployment_id, installed, update) = install_then_register_update().await;
    let update_release = update.release_id.clone().unwrap();
    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Running,
        &update_release,
        |metadata| metadata.setup_update_authorization = None,
    )
    .await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let restored = stored(&fixture, &deployment_id).await;

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    assert_eq!(
        stored(&fixture, &deployment_id).await.updated_at,
        restored.updated_at,
        "the re-sent registration writes nothing"
    );
    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Running,
        fixture.release_id.as_deref().unwrap(),
        |_| {},
    )
    .await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(after.current_release_id, restored.current_release_id);
    assert!(!after.stack_state.unwrap().resources.contains_key("extras"));
}

/// A resend is recognised only as the same request: the restore accepts the update's release id,
/// so the resend carrying it is accepted too, and writes nothing.
#[tokio::test]
async fn a_rollback_sent_with_the_updates_release_is_accepted_again_unchanged() {
    let (fixture, deployment_id, installed, update) = install_then_register_update().await;
    let mut rollback = installed.clone();
    rollback.release_id = update.release_id.clone();
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &rollback).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let restored = stored(&fixture, &deployment_id).await;
    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Running,
        restored.current_release_id.as_deref().unwrap(),
        |_| {},
    )
    .await;
    let settled = stored(&fixture, &deployment_id).await;

    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &rollback).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(after.updated_at, settled.updated_at, "nothing was written");
    assert_eq!(after.current_release_id, settled.current_release_id);
}

/// After a restore, a registration of the same artifact that changes an ordinary input or a
/// stack setting is a new registration: its change is saved, not dropped as a resend.
#[tokio::test]
async fn a_registration_after_a_restore_that_changes_settings_is_saved() {
    let (fixture, deployment_id, installed, _update) = install_then_register_update().await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let restored = stored(&fixture, &deployment_id).await;
    report_deployment(
        &fixture,
        &deployment_id,
        DeploymentStatus::Running,
        restored.current_release_id.as_deref().unwrap(),
        |_| {},
    )
    .await;

    let mut changed = installed.clone();
    changed.release_id = restored.current_release_id.clone();
    changed.stack_settings.updates = alien_core::UpdatesMode::ApprovalRequired;
    changed
        .input_values
        .insert("note".to_string(), serde_json::json!("changed"));
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &changed).await;
    // Not short-circuited as a resend: it takes the normal import path, whatever that decides.
    let after = stored(&fixture, &deployment_id).await;
    let saved = status == StatusCode::OK
        && after.stack_settings.as_ref().map(|s| s.updates)
            == Some(alien_core::UpdatesMode::ApprovalRequired);
    assert!(saved, "status {status}, body = {json:#}");
}

/// The way back is kept only while a CloudFormation rollback can still be running, and only
/// with the release the deployment ran: otherwise the rollback is refused as before.
#[tokio::test]
async fn a_rollback_is_not_accepted_late_or_without_the_previous_release() {
    for expire in [true, false] {
        let (fixture, deployment_id, installed, update) = install_then_register_update().await;
        let update_release = update.release_id.clone().unwrap();
        report_deployment(
            &fixture,
            &deployment_id,
            DeploymentStatus::Running,
            &update_release,
            |metadata| {
                metadata.setup_update_authorization = None;
                let previous = metadata.previous_setup.as_mut().unwrap();
                if expire {
                    previous.recorded_at = chrono::Utc::now() - chrono::Duration::hours(3);
                } else {
                    previous.release_id = None;
                    previous.running_release_id = None;
                }
            },
        )
        .await;
        let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
        assert!(
            status.is_client_error(),
            "expire={expire}: {status} {json:#}"
        );
        let after = stored(&fixture, &deployment_id).await;
        assert_eq!(
            after.current_release_id.as_deref(),
            Some(update_release.as_str())
        );
        assert!(after.stack_state.unwrap().resources.contains_key("extras"));
    }
}

/// A rollback registered while the update is pending but its setup was never imported keeps the
/// pending update: nothing was imported, so there is nothing to undo. Refreshes and heartbeats
/// that change the held resources' status or outputs do not make it look imported.
#[tokio::test]
async fn a_rollback_of_a_never_imported_pending_update_changes_nothing() {
    let (fixture, deployment_id, installed, _update) = install_then_register_update().await;
    // The hosted product registers the update without importing its resources into the manager's
    // state: report the state as it was before, with a refreshed status on what it holds.
    report_deployment_state(
        &fixture,
        &deployment_id,
        DeploymentStatus::Running,
        fixture.release_id.as_deref().unwrap(),
        |_| {},
        |state| {
            let state = state.as_mut().unwrap();
            state.resources.remove("extras");
            for resource in state.resources.values_mut() {
                resource.retry_attempt += 1;
            }
        },
    )
    .await;
    let before = stored(&fixture, &deployment_id).await;
    assert!(before
        .runtime_metadata
        .as_ref()
        .unwrap()
        .setup_update_authorization
        .is_some());
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    assert!(
        after
            .runtime_metadata
            .as_ref()
            .unwrap()
            .setup_update_authorization
            .is_some(),
        "the pending update is kept"
    );
    assert_eq!(
        serde_json::to_value(&after.stack_state).unwrap(),
        serde_json::to_value(&before.stack_state).unwrap()
    );
}

/// A rollback registration whose controlling answer is held only by the group is accepted, as the
/// normal import accepts it: the group's answers count when the previous setup's inputs are checked.
#[tokio::test]
async fn a_rollback_resolves_answers_the_group_holds() {
    let inputs = serde_json::json!([
        {"id":"endpoint", "kind":"string", "providedBy":["deployer"], "required":false,
         "label":"Endpoint", "description":"Service endpoint",
         "when":{"input":"enabled","equals":true}},
        {"id":"enabled", "kind":"boolean", "providedBy":["developer","deployer"], "required":true,
         "label":"Enabled", "description":"Enable service"}
    ]);
    let (fixture, deployment_id, installed, _update) = install_then_register_update_with_inputs(
        Some(inputs),
        HashMap::from([("enabled".into(), serde_json::json!(true))]),
    )
    .await;
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(
        after.current_release_id.as_deref(),
        fixture.release_id.as_deref(),
        "the deployment returned to the previous setup's release"
    );
    assert!(after
        .runtime_metadata
        .as_ref()
        .unwrap()
        .setup_update_authorization
        .is_none());
}

/// A deployer secret value sent for an input whose controlling answer is off by its default is
/// dropped by the normal import, so the early secret check must not refuse it.
#[tokio::test]
async fn an_unused_secret_value_is_not_refused_when_its_controller_defaults_to_off() {
    let mut stack = stack_with_storage("assets");
    stack.inputs = serde_json::from_value(serde_json::json!([
        {"id":"token", "kind":"secret", "providedBy":["deployer"], "required":false,
         "label":"Token", "description":"Optional token",
         "when":{"input":"useToken","equals":true}},
        {"id":"useToken", "kind":"boolean", "providedBy":["deployer"], "required":false,
         "default":{"type":"boolean","value":false}, "label":"Use token", "description":"Use a token"}
    ]))
    .unwrap();
    let fixture = make_fixture(Some(stack)).await;
    let mut body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    body.input_values
        .insert("token".into(), serde_json::json!("unused"));
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
}

/// The deployer declined a gated resource by leaving it out of the setup, which answers its gate
/// off even though the request omits the value and the default is on. A secret that only applies
/// when the gate is on is unused, so the early secret check must not refuse it.
#[tokio::test]
async fn an_unused_secret_value_is_not_refused_when_the_controller_is_answered_off_by_presence() {
    let mut stack = stack_with_gated_storage("assets", "extras");
    stack.inputs.push(
        serde_json::from_value(serde_json::json!({
            "id":"token", "kind":"secret", "providedBy":["deployer"], "required":false,
            "label":"Token", "description":"Optional token",
            "when":{"input":"extrasEnabled","equals":true}
        }))
        .unwrap(),
    );
    let fixture = make_fixture(Some(stack)).await;
    let mut body = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    body.resources.push(ImportedResource {
        id: "deployer-secrets".to_string(),
        resource_type: alien_core::Vault::RESOURCE_TYPE.into(),
        import_data: serde_json::json!({
            "accountId": "123456789012",
            "region": "us-east-1",
            "parameterPrefix": "acme-prod-deployer-secrets"
        }),
    });
    body.input_values
        .insert("token".into(), serde_json::json!("unused"));
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &body).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
}

/// A deployment on installed release A whose setup update to release B (which adds a frozen
/// store) is in `update_status`, with B wanted. Returns the fixture, the deployment and B.
async fn deployment_with_update_in_status(
    update_status: DeploymentStatus,
) -> (Fixture, String, String) {
    let fixture = make_fixture_with_group_inputs(
        Platform::Aws,
        Some(stack_with_storage("assets")),
        HashMap::new(),
    )
    .await;
    let installed = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &installed).await;
    assert_eq!(status, StatusCode::CREATED, "body = {json:#}");
    let deployment_id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    mark_imported_deployment_running(&fixture, &deployment_id, stack_with_storage("assets")).await;
    // Release B adds a frozen store; its apply failed.
    let stack_b = Stack::new("imported".to_string())
        .add(
            Storage::new("assets".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            Storage::new("extras".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .build();
    let release_b = fixture
        .state
        .release_store
        .create_release(
            &alien_manager::auth::Subject::system(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(Platform::Aws, stack_b.clone())]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap()
        .id;
    let running = stored(&fixture, &deployment_id).await;
    fixture
        .deployment_store
        .reconcile(
            &alien_manager::auth::Subject::system(),
            ReconcileData {
                deployment_id: running.id.clone(),
                session: "test-failed-update".to_string(),
                execution_claim: None,
                state: DeploymentState {
                    status: update_status,
                    platform: running.platform,
                    current_release: Some(ReleaseInfo {
                        release_id: fixture.release_id.clone(),
                        version: None,
                        description: None,
                        stack: stack_with_storage("assets"),
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    target_release: Some(ReleaseInfo {
                        release_id: Some(release_b.clone()),
                        version: None,
                        description: None,
                        stack: stack_b,
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    stack_state: running.stack_state.clone(),
                    error: None,
                    environment_info: running.environment_info.clone(),
                    runtime_metadata: running.runtime_metadata.clone(),
                    retry_requested: false,
                    protocol_version: running.deployment_protocol_version,
                },
                update_heartbeat: false,
                suggested_delay_ms: None,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
                capabilities: vec![],
                operator_version: None,
                operations_report: None,
            },
        )
        .await
        .expect("the failed update is recorded");
    fixture
        .deployment_store
        .set_deployment_desired_release(
            &alien_manager::auth::Subject::system(),
            &deployment_id,
            &release_b,
        )
        .await
        .expect("the update's release is wanted");
    (fixture, deployment_id, release_b)
}

/// A setup update's apply failed: the deployment is `update-failed` on the installed release A
/// with the update's release B wanted. The stack's rollback registers the installed setup again,
/// resolved against A. The registration is accepted, the deployment stays on A and its setup, and
/// the wanted release is not changed by the registration.
#[tokio::test]
async fn the_installed_setup_registered_again_after_a_failed_update_is_accepted() {
    let (fixture, deployment_id, release_b) =
        deployment_with_update_in_status(DeploymentStatus::UpdateFailed).await;
    let before = stored(&fixture, &deployment_id).await;
    assert_eq!(before.status, "update-failed");
    assert_eq!(
        before.desired_release_id.as_deref(),
        Some(release_b.as_str())
    );

    // The registration names the installed release A.
    let mut rollback = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    rollback.release_id = fixture.release_id.clone();
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &rollback).await;
    assert_eq!(status, StatusCode::OK, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    // Nothing is rescheduled: the deployment is still failed, still on A, still wanting B.
    assert_eq!(after.status, "update-failed");
    assert_eq!(after.desired_release_id, before.desired_release_id);
    assert_eq!(after.current_release_id, before.current_release_id);
    assert_eq!(after.setup_fingerprint, before.setup_fingerprint);
    assert_eq!(
        serde_json::to_value(&after.stack_state).unwrap(),
        serde_json::to_value(&before.stack_state).unwrap()
    );
}

/// The same registration while B is applying is asked to retry (503), never refused for good and
/// never written.
#[tokio::test]
async fn the_installed_setup_registered_again_while_the_update_applies_is_asked_to_retry() {
    let (fixture, deployment_id, _release_b) =
        deployment_with_update_in_status(DeploymentStatus::Updating).await;
    let before = stored(&fixture, &deployment_id).await;
    assert_eq!(before.status, "updating");
    let mut rollback = aws_s3_import_request("acme-prod", "us-east-1", "assets", "acme-imports");
    rollback.release_id = fixture.release_id.clone();
    let (status, json) = post_import(&fixture, Some(&fixture.dg_token), &rollback).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body = {json:#}");
    let after = stored(&fixture, &deployment_id).await;
    assert_eq!(after.status, "updating");
    assert_eq!(after.updated_at, before.updated_at);
}

#[path = "stack_import/queued_update.rs"]
mod queued_update;
