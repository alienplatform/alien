//! Integration test for the OCI registry proxy.
//!
//! Starts a local OCI registry, builds and pushes a real image using dockdash,
//! starts an alien-manager with the proxy routes + local artifact registry binding,
//! then verifies the proxy works end-to-end — including actually pulling the image
//! through the proxy.
//!
//! All local, no cloud credentials needed. Uses the same `ArtifactRegistry` binding
//! trait that ECR/GAR/ACR implement, so if this test passes, the proxy works for
//! cloud registries too (cloud bindings are tested separately).

use std::collections::HashMap;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use bollard::query_parameters::{CreateImageOptions, RemoveImageOptions};
use container_registry::ContainerRegistry;
use futures_util::StreamExt;

use alien_core::{Platform, ReadinessProbe, ResourceLifecycle, Stack, Worker, WorkerCode};
use alien_manager::auth::{Role, Scope, Subject, SubjectKind};
use alien_manager::config::ManagerConfig;
use alien_manager::stores::sqlite::{
    SqliteDatabase, SqliteDeploymentStore, SqliteReleaseStore, SqliteTokenStore,
};
use alien_manager::traits::{
    CreateDeploymentGroupParams, CreateDeploymentParams, CreateReleaseParams, CreateTokenParams,
    DeploymentStore, ReleaseStore, TokenStore, TokenType,
};
use alien_manager::AlienManagerBuilder;
use oci_client::client::{Client as OciClient, ClientConfig as OciClientConfig, ClientProtocol};
use oci_client::manifest::OciManifest;
use oci_client::secrets::RegistryAuth;
use oci_client::Reference;
use sha2::{Digest, Sha256};

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

/// Workspace-admin caller used to drive store operations in tests.
fn test_subject() -> Subject {
    Subject {
        kind: SubjectKind::ServiceAccount {
            id: "test".to_string(),
        },
        workspace_id: "default".to_string(),
        scope: Scope::Workspace,
        role: Role::WorkspaceAdmin,
        bearer_token: String::new(),
    }
}

/// Build a typed Stack with a single Worker resource pointing at the given image.
fn test_stack(stack_id: &str, function_id: &str, image_uri: &str) -> Stack {
    let function = Worker::new(function_id.to_string())
        .code(WorkerCode::Image {
            image: image_uri.to_string(),
        })
        .permissions("execution".to_string())
        .public_endpoint(alien_core::WorkerPublicEndpoint {
            name: "api".to_string(),
            host_label: None,
            wildcard_subdomains: false,
        })
        .memory_mb(256)
        .timeout_seconds(30)
        .expect("literal Worker timeout is within supported range")
        .commands_enabled(false)
        .readiness_probe(ReadinessProbe::default())
        .build();

    Stack::new(stack_id.to_string())
        .add(function, ResourceLifecycle::Live)
        .build()
}

/// Build a minimal empty Stack (for DeploymentState.current_release where
/// only the release_id matters, not the stack contents).
fn empty_stack(stack_id: &str) -> Stack {
    Stack::new(stack_id.to_string()).build()
}

/// Everything this test binary logs at WARN and above, for tests that check what an operator
/// would find in the manager's logs. The in-process manager logs through the global subscriber.
fn captured_logs() -> &'static Arc<Mutex<Vec<u8>>> {
    static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Arc::new(Mutex::new(Vec::new()));
        let writer = logs.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || CapturedWriter(writer.clone()))
            .init();
        logs
    })
}

struct CapturedWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Test infrastructure
// ---------------------------------------------------------------------------

/// Start a local OCI registry on a random port (no auth — matches production).
/// The real security boundary is the manager's registry proxy (deployment tokens).
async fn start_local_registry() -> (String, tokio::task::JoinHandle<()>) {
    let running = ContainerRegistry::builder()
        .build_for_testing()
        .run_in_background();
    let host = format!("localhost:{}", running.bound_addr().port());

    let handle = tokio::spawn(async move {
        let _guard = running;
        tokio::time::sleep(Duration::from_secs(300)).await;
    });

    (host, handle)
}

/// Build and push a minimal OCI image to the local registry using dockdash.
/// Returns the full image URI (e.g., "localhost:12345/ns/repo:tag").
async fn build_and_push_image(registry_url: &str, repo_path: &str, tag: &str) -> String {
    // Build a single-layer image with a small test file
    let layer = dockdash::Layer::builder()
        .unwrap()
        .data("app/test.txt", b"hello from proxy integration test\n", None)
        .unwrap()
        .build()
        .await
        .unwrap();

    let temp_dir = tempfile::tempdir().unwrap();
    let image_name = format!("{}/{}:{}", registry_url, repo_path, tag);
    let output_file = temp_dir.path().join("image.oci.tar");

    let (image, _diagnostics) = dockdash::Image::builder()
        .platform("linux", &dockdash::Arch::Amd64)
        .layer(layer)
        .cmd(vec!["cat".to_string(), "/app/test.txt".to_string()])
        .output_to(output_file)
        .output_name_and_tag(&image_name)
        .build()
        .await
        .unwrap();

    // Push to local registry
    let push_opts = dockdash::PushOptions {
        auth: dockdash::RegistryAuth::Anonymous,
        protocol: dockdash::ClientProtocol::Http,
        ..Default::default()
    };

    image.push(&image_name, &push_opts).await.unwrap();
    image_name
}

async fn wait_for_health(url: &str) {
    let client = reqwest::Client::new();
    for _ in 0..50 {
        if client
            .get(format!("{}/health", url))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("Manager did not become healthy at {}", url);
}

fn hash_token(raw: &str) -> (String, String) {
    let key_hash = {
        let mut hasher = Sha256::new();
        hasher.update(raw.as_bytes());
        format!("{:x}", hasher.finalize())
    };
    let key_prefix = raw[..12.min(raw.len())].to_string();
    (key_prefix, key_hash)
}

struct TestSetup {
    manager_url: String,
    admin_token: String,
    deployment_token: String,
    deployment_id: String,
    release_store: Arc<dyn ReleaseStore>,
    deployment_store: Arc<dyn DeploymentStore>,
    _server_handle: tokio::task::JoinHandle<()>,
    _registry_handle: tokio::task::JoinHandle<()>,
    _state_dir: PathBuf,
}

/// Full test setup: registry + image + manager + deployment.
async fn setup() -> TestSetup {
    setup_with_repository("artifacts/test-fn", false).await
}

async fn setup_with_repository(repository: &str, configure_routing: bool) -> TestSetup {
    let (registry_url, registry_handle) = start_local_registry().await;

    // Build and push a real image using dockdash
    // Two-level path required by container-registry: namespace/repo
    let image_uri = build_and_push_image(&registry_url, repository, "v1").await;

    // Start manager
    // Keep the listener reserved while stores and routing are initialized.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let competing = TcpListener::bind(("127.0.0.1", port))
        .expect_err("the fixture must reserve its port throughout manager setup");
    assert_eq!(competing.kind(), std::io::ErrorKind::AddrInUse);
    let manager_url = format!("http://127.0.0.1:{}", port);
    let state_dir = tempfile::tempdir().unwrap();
    let state_path = state_dir.path().to_path_buf();

    // Configure local artifact registry binding
    let binding = alien_core::bindings::ArtifactRegistryBinding::local(registry_url.clone(), None);
    let binding_json = serde_json::to_string(&binding).unwrap();
    // Binding name "artifacts" → env var ALIEN_ARTIFACTS_BINDING
    std::env::set_var("ALIEN_ARTIFACTS_BINDING", &binding_json);

    // Create DB + admin token
    let db_path = state_path.join("test.db");
    let db = Arc::new(
        SqliteDatabase::new(&db_path.to_string_lossy())
            .await
            .unwrap(),
    );
    let token_store: Arc<dyn TokenStore> = Arc::new(SqliteTokenStore::new(db.clone()));

    let admin_raw = format!(
        "ax_admin_{}",
        uuid::Uuid::new_v4().to_string().replace('-', "")
    );
    let (admin_prefix, admin_hash) = hash_token(&admin_raw);
    token_store
        .create_token(CreateTokenParams {
            token_type: TokenType::Admin,
            key_prefix: admin_prefix,
            key_hash: admin_hash,
            deployment_group_id: None,
            deployment_id: None,
        })
        .await
        .unwrap();

    let config = ManagerConfig {
        port,
        host: "127.0.0.1".to_string(),
        db_path: Some(db_path),
        state_dir: Some(state_path.clone()),
        deployment_interval_secs: 999,
        heartbeat_interval_secs: 999,
        self_heartbeat_interval_secs: 999,
        otlp_endpoint: None,
        base_url: Some(manager_url.clone()),
        releases_url: None,
        targets: vec![],
        supported_aws_regions: Vec::new(),
        disable_deployment_loop: true,
        disable_heartbeat_loop: true,
        enable_local_log_ingest: false,
        stop_local_containers_on_shutdown: false,
        allowed_origins: None,
        response_signing_key: b"test-signing-key".to_vec(),
    };

    // Create SQLite stores for test data setup (same DB as manager will use)
    let deployment_store: Arc<dyn DeploymentStore> =
        Arc::new(SqliteDeploymentStore::new(db.clone()));
    let release_store: Arc<dyn ReleaseStore> = Arc::new(SqliteReleaseStore::new(db.clone()));

    // Create release with the pushed image
    let stack = test_stack("test-stack", "test-fn", &image_uri);

    let release = release_store
        .create_release(
            &test_subject(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(Platform::Local, stack)]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap();

    // Create deployment group + deployment
    let dg = deployment_store
        .create_deployment_group(
            &test_subject(),
            CreateDeploymentGroupParams {
                name: "test-group".to_string(),
                max_deployments: 100,
                setup: Default::default(),
            },
        )
        .await
        .unwrap();

    // Create deployment with a deployment token for proxy pull auth
    let deploy_raw = format!(
        "ax_deploy_{}",
        uuid::Uuid::new_v4().to_string().replace('-', "")
    );

    let dep = deployment_store
        .create_deployment(
            &test_subject(),
            CreateDeploymentParams {
                deployment_protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                name: "test-deployment".to_string(),
                deployment_group_id: dg.id.clone(),
                platform: Platform::Local,
                base_platform: None,
                stack_settings: alien_core::StackSettings {
                    deployment_model: alien_core::DeploymentModel::Pull,
                    ..Default::default()
                },
                stack_state: None,
                environment_variables: None,
                public_subdomain: None,
                input_values: Default::default(),
                setup_item: None,
                deployment_token: Some(deploy_raw.clone()),
            },
        )
        .await
        .unwrap();

    // Set the deployment to "running" with the release assigned.
    // We need to reconcile to set current_release_id so the proxy can find the release.
    {
        let state = alien_core::DeploymentState {
            status: alien_core::DeploymentStatus::Running,
            platform: Platform::Local,
            current_release: Some(alien_core::ReleaseInfo {
                release_id: Some(release.id.clone()),
                version: None,
                description: None,
                stack: empty_stack("test-stack"),
                signed: None,
                signer_lists: Vec::new(),
            }),
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        deployment_store
            .reconcile(
                &test_subject(),
                alien_manager::traits::ReconcileData {
                    deployment_id: dep.id.clone(),
                    session: "test-setup".to_string(),
                    execution_claim: None,
                    state,
                    update_heartbeat: false,
                    heartbeats: vec![],
                    observed_inventory_batches: vec![],
                    suggested_delay_ms: None,
                    capabilities: vec![],
                    operator_version: None,
                    operations_report: None,
                },
            )
            .await
            .unwrap();
    }

    // Also set desired_release_id (so the proxy can find the release)
    deployment_store
        .set_desired_release(&test_subject(), &release.id, Some(Platform::Local))
        .await
        .unwrap();

    // Build and start the manager (using the same DB with pre-created data)
    // Create a bindings provider that can load the local artifact registry
    let mut env_map: HashMap<String, String> = std::env::vars().collect();
    env_map.insert("ALIEN_ARTIFACTS_BINDING".to_string(), binding_json.clone());
    // The legacy proxy tests exercise the artifacts binding fallback. Project scoping also
    // needs the canonical binding that registers a repository route at startup.
    if configure_routing {
        env_map.insert(
            "ALIEN_ARTIFACT_REGISTRY_BINDING".to_string(),
            binding_json.clone(),
        );
    }
    env_map.insert("ALIEN_DEPLOYMENT_TYPE".to_string(), "local".to_string());
    let bindings_provider = Arc::new(
        alien_bindings::BindingsProvider::from_env(env_map)
            .await
            .expect("Failed to create bindings provider"),
    );

    let toml_config = alien_manager::standalone_config::ManagerTomlConfig::default();
    let manager = AlienManagerBuilder::new(config)
        .token_store(token_store.clone())
        .bindings_provider(bindings_provider)
        .with_standalone_defaults(&toml_config)
        .await
        .unwrap()
        .build()
        .await
        .unwrap();

    // Create the deployment token in the token store so the proxy can validate it
    let (deploy_prefix, deploy_hash) = hash_token(&deploy_raw);
    token_store
        .create_token(CreateTokenParams {
            token_type: TokenType::Deployment,
            key_prefix: deploy_prefix,
            key_hash: deploy_hash,
            deployment_group_id: Some(dg.id),
            deployment_id: Some(dep.id.clone()),
        })
        .await
        .unwrap();

    // Start server
    let server_handle = tokio::spawn(async move {
        manager.start_with_listener(listener).await.unwrap();
    });
    wait_for_health(&manager_url).await;

    // Keep state_dir alive
    std::mem::forget(state_dir);

    TestSetup {
        manager_url,
        admin_token: admin_raw,
        deployment_token: deploy_raw,
        deployment_id: dep.id,
        release_store,
        deployment_store,
        _server_handle: server_handle,
        _registry_handle: registry_handle,
        _state_dir: state_path,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Auth: no token → 401, bad token → 401, valid token → 200.
#[tokio::test]
async fn test_proxy_auth() {
    let s = setup().await;
    let client = reqwest::Client::new();

    // No auth
    let resp = client
        .get(format!("{}/v2/", s.manager_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "No auth should be 401");
    assert_eq!(
        resp.headers()
            .get("www-authenticate")
            .and_then(|value| value.to_str().ok()),
        Some("Basic realm=\"alien-manager\"")
    );

    // Reverse proxies commonly normalize the trailing slash away. The OCI
    // client must receive the same challenge from the normalized path.
    let resp = client
        .get(format!("{}/v2", s.manager_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "Normalized version path should be 401");
    assert_eq!(
        resp.headers()
            .get("www-authenticate")
            .and_then(|value| value.to_str().ok()),
        Some("Basic realm=\"alien-manager\"")
    );

    // Invalid Bearer
    let resp = client
        .get(format!("{}/v2/", s.manager_url))
        .header("Authorization", "Bearer bad-token")
        .send()
        .await
        .unwrap();
    assert!(
        resp.status() == 401 || resp.status() == 403,
        "Bad token: got {}",
        resp.status()
    );

    // Valid Bearer
    let resp = client
        .get(format!("{}/v2/", s.manager_url))
        .header("Authorization", format!("Bearer {}", s.admin_token))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "Valid admin token should be 200");

    // Valid deployment token
    let resp = client
        .get(format!("{}/v2/", s.manager_url))
        .header("Authorization", format!("Bearer {}", s.deployment_token))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "Valid deploy token should be 200");

    // Basic auth (password = deployment token)
    let resp = client
        .get(format!("{}/v2/", s.manager_url))
        .basic_auth("deployment", Some(&s.deployment_token))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "Basic auth with deploy token should be 200"
    );
}

/// Unknown image path → 404.
#[tokio::test]
async fn test_proxy_unknown_image_404() {
    let s = setup().await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!(
            "{}/v2/nonexistent/repo/manifests/latest",
            s.manager_url
        ))
        .header("Authorization", format!("Bearer {}", s.deployment_token))
        .send()
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        403,
        "Unknown repo should be denied (not in release)"
    );
}

/// Manifest fetch through the proxy.
#[tokio::test]
async fn test_proxy_manifest_fetch() {
    let s = setup().await;
    let client = reqwest::Client::new();

    // The image was pushed as localhost:{port}/artifacts/test-fn:v1
    // The proxy path strips the registry host: /v2/artifacts/test-fn/manifests/v1
    let resp = client
        .get(format!(
            "{}/v2/artifacts/test-fn/manifests/v1",
            s.manager_url
        ))
        .header("Authorization", format!("Bearer {}", s.deployment_token))
        .send()
        .await
        .unwrap();

    let status = resp.status();
    let content_type = resp
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap_or("").to_string());
    let body = resp.text().await.unwrap();

    assert_eq!(status, 200, "Manifest fetch should be 200. Body: {}", body);
    assert!(
        content_type.as_deref().unwrap_or("").contains("manifest"),
        "Content-Type should be OCI manifest type, got: {:?}",
        content_type
    );

    // Body should be valid JSON
    let manifest: serde_json::Value =
        serde_json::from_str(&body).expect("Manifest should be valid JSON");
    assert_eq!(manifest["schemaVersion"], 2);
}

/// A controller with no deployment token reads its deployment's release image with the bounded
/// pull credential the manager issues for that deployment.
#[tokio::test]
async fn the_managers_pull_credential_reads_its_deployments_release_image() {
    use alien_manager::auth::runtime_capability::{
        RuntimeCredentials, RuntimeGrant, RuntimePurpose,
    };

    let s = setup().await;
    let key = alien_manager::bootstrap::runtime_capability_key(&s._state_dir).unwrap();
    let credentials = RuntimeCredentials::new(s.manager_url.clone(), key).unwrap();
    let token = credentials
        .issue(
            RuntimeGrant {
                workspace_id: "default".into(),
                project_id: "default".into(),
                deployment_id: s.deployment_id.clone(),
                component_id: "registry-controller".into(),
                purpose: RuntimePurpose::RegistryPull,
            },
            chrono::Utc::now() + chrono::Duration::hours(1),
        )
        .unwrap()
        .token;
    let resp = reqwest::Client::new()
        .get(format!(
            "{}/v2/artifacts/test-fn/manifests/v1",
            s.manager_url
        ))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
}

/// Pull the manifest and blob through the proxy using oci-client — end-to-end test.
#[tokio::test]
async fn test_proxy_pull_manifest_and_blob() {
    let s = setup().await;

    // Use oci-client with HTTP protocol to pull through the proxy
    let manager_host = s.manager_url.strip_prefix("http://").unwrap();

    let client = OciClient::new(OciClientConfig {
        protocol: ClientProtocol::Http,
        ..Default::default()
    });

    // Auth with deployment token via Basic auth
    let auth = RegistryAuth::Basic("deployment".to_string(), s.deployment_token.clone());
    client.store_auth_if_needed(manager_host, &auth).await;

    // Pull manifest through proxy
    let proxy_ref: Reference = format!("{}/artifacts/test-fn:v1", manager_host)
        .parse()
        .unwrap();

    let (manifest, manifest_digest) = client
        .pull_manifest(&proxy_ref, &auth)
        .await
        .expect("Should be able to pull manifest through proxy");

    println!("Pulled manifest through proxy! Digest: {}", manifest_digest);

    // Verify manifest has the expected structure
    match manifest {
        OciManifest::Image(img_manifest) => {
            assert_eq!(img_manifest.schema_version, 2);
            assert!(
                !img_manifest.layers.is_empty(),
                "Manifest should have layers"
            );

            // Pull the config blob through the proxy
            let config_desc = &img_manifest.config;
            println!(
                "Pulling config blob {} through proxy...",
                config_desc.digest
            );

            let mut blob_data = Vec::new();
            client
                .pull_blob(&proxy_ref, config_desc, &mut blob_data)
                .await
                .expect("Should be able to pull config blob through proxy");

            println!(
                "Pulled config blob through proxy: {} bytes",
                blob_data.len()
            );
        }
        _ => panic!("Expected OCI Image Manifest"),
    }
}

/// Pull the image through the proxy using Bollard (Docker daemon).
/// This is the most realistic test — it's exactly how kubelet or `docker pull` works.
/// Requires Docker to be running.
///
/// NOTE: The `container-registry` test server doesn't support manifest-by-digest
/// lookups (Docker resolves tag → digest, then re-fetches by digest). So the full
/// pull doesn't complete on the test registry. With real cloud registries (ECR/GAR/ACR)
/// this works because they fully implement the OCI distribution spec.
/// This test verifies that: Docker connects, authenticates via Basic auth, and
/// the proxy correctly routes the initial manifest request.
#[tokio::test]
#[ignore = "requires a Docker engine and reachable registry proxy"]
async fn test_proxy_pull_with_bollard() {
    let s = setup().await;

    let docker = alien_local::connect_docker().expect("selected Docker endpoint initializes");
    docker
        .ping()
        .await
        .expect("selected Docker engine is reachable");

    let manager_host = s.manager_url.strip_prefix("http://").unwrap();
    let image_ref = format!("{}/artifacts/test-fn", manager_host);
    let image_tag = "v1";

    println!(
        "Pulling {}/{}:{} via Bollard...",
        manager_host, "artifacts/test-fn", image_tag
    );

    // Configure Docker credentials to authenticate with the proxy
    let creds = bollard::auth::DockerCredentials {
        username: Some("deployment".to_string()),
        password: Some(s.deployment_token.clone()),
        serveraddress: Some(format!("http://{}", manager_host)),
        ..Default::default()
    };

    // Pull the image through the proxy
    let mut pull_stream = docker.create_image(
        Some(CreateImageOptions {
            from_image: Some(image_ref.clone()),
            tag: Some(image_tag.to_string()),
            ..Default::default()
        }),
        None,
        Some(creds),
    );

    while let Some(result) = pull_stream.next().await {
        match result {
            Ok(info) => {
                if let Some(status) = &info.status {
                    println!("Pull status: {}", status);
                }
            }
            Err(e) => {
                panic!("Bollard pull through proxy failed: {}", e);
            }
        }
    }

    println!("Successfully pulled image through proxy via Bollard!");

    // Clean up: remove the pulled image from Docker
    let full_image = format!("{}:{}", image_ref, image_tag);
    let _ = docker
        .remove_image(&full_image, None::<RemoveImageOptions>, None)
        .await;
}

/// Push auth: deployment tokens should be REJECTED (403), admin tokens should succeed.
#[tokio::test]
async fn test_proxy_push_auth() {
    let s = setup().await;
    let client = reqwest::Client::new();

    // Deployment token should NOT be able to push (403)
    let resp = client
        .post(format!("{}/v2/test-repo/blobs/uploads/", s.manager_url))
        .header("Authorization", format!("Bearer {}", s.deployment_token))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        403,
        "Deployment tokens should not be able to push. Got: {}",
        resp.status()
    );

    // PUT manifest with deployment token → 403
    let resp = client
        .put(format!("{}/v2/test-repo/manifests/v1", s.manager_url))
        .header("Authorization", format!("Bearer {}", s.deployment_token))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        403,
        "Deployment tokens should not push manifests"
    );

    // Both upload-init forms must reach the upstream registry. Reverse
    // proxies commonly normalize the trailing slash away.
    for suffix in ["blobs/uploads/", "blobs/uploads"] {
        let resp = client
            .post(format!("{}/v2/artifacts/test-repo/{suffix}", s.manager_url))
            .header("Authorization", format!("Bearer {}", s.admin_token))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            202,
            "Authenticated upload init for {suffix} should reach the upstream registry"
        );
    }
}

/// End-to-end: push an image through the proxy, then pull it back and verify content.
///
/// This is the canonical test for the proxy-first architecture:
/// 1. Build an OCI image with dockdash
/// 2. Push it through the manager's /v2/ proxy (admin auth)
/// 3. Create a release with the proxy URI
/// 4. Pull it through the proxy (deployment token auth)
/// 5. Verify the pulled content matches what was pushed
#[tokio::test]
async fn test_proxy_push_then_pull() {
    let s = setup().await;

    // Build a fresh image (different from the one in setup)
    let layer = dockdash::Layer::builder()
        .unwrap()
        .data(
            "app/pushed-through-proxy.txt",
            b"pushed through proxy!\n",
            None,
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let temp_dir = tempfile::tempdir().unwrap();
    let manager_host = s.manager_url.strip_prefix("http://").unwrap();
    let proxy_image_name = format!("{}/artifacts/proxy-push-test:v1", manager_host);
    let output_file = temp_dir.path().join("proxy-push.oci.tar");

    let (image, _) = dockdash::Image::builder()
        .platform("linux", &dockdash::Arch::Amd64)
        .layer(layer)
        .cmd(vec![
            "cat".to_string(),
            "/app/pushed-through-proxy.txt".to_string(),
        ])
        .output_to(output_file)
        .output_name_and_tag(&proxy_image_name)
        .build()
        .await
        .unwrap();

    // Push through the proxy with admin auth
    let push_opts = dockdash::PushOptions {
        auth: dockdash::RegistryAuth::Basic("admin".to_string(), s.admin_token.clone()),
        protocol: dockdash::ClientProtocol::Http,
        ..Default::default()
    };

    println!("Pushing image through proxy: {}", proxy_image_name);
    image
        .push(&proxy_image_name, &push_opts)
        .await
        .expect("Push through proxy should succeed");
    println!("Push succeeded!");

    // Create a release with the proxy image URI (simulates `alien release`
    // which pushes through proxy then creates the release with the proxy URI).
    let proxy_stack = test_stack("test-stack-proxy", "proxy-push-test", &proxy_image_name);

    let new_release = s
        .release_store
        .create_release(
            &test_subject(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(Platform::Local, proxy_stack)]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .expect("Create release should succeed");
    println!("Created release {} with proxy image", new_release.id);

    // Point the deployment at the new release via reconcile (sets current_release_id)
    {
        let state = alien_core::DeploymentState {
            status: alien_core::DeploymentStatus::Running,
            platform: Platform::Local,
            current_release: Some(alien_core::ReleaseInfo {
                release_id: Some(new_release.id.clone()),
                version: None,
                description: None,
                stack: empty_stack("test-stack-proxy"),
                signed: None,
                signer_lists: Vec::new(),
            }),
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        s.deployment_store
            .reconcile(
                &test_subject(),
                alien_manager::traits::ReconcileData {
                    deployment_id: s.deployment_id.clone(),
                    session: "push-test".to_string(),
                    execution_claim: None,
                    state,
                    update_heartbeat: false,
                    heartbeats: vec![],
                    observed_inventory_batches: vec![],
                    suggested_delay_ms: None,
                    capabilities: vec![],
                    operator_version: None,
                    operations_report: None,
                },
            )
            .await
            .expect("Reconcile with new release should succeed");
    }

    // Now pull through the proxy using the deployment token
    let pull_client = OciClient::new(OciClientConfig {
        protocol: ClientProtocol::Http,
        ..Default::default()
    });

    let auth = RegistryAuth::Basic("deployment".to_string(), s.deployment_token.clone());

    // Pull manifest through proxy
    let proxy_ref: Reference = proxy_image_name.parse().unwrap();
    let (manifest, digest) = pull_client
        .pull_manifest(&proxy_ref, &auth)
        .await
        .expect("Should pull manifest of proxy-pushed image");

    println!("Pulled manifest! Digest: {}", digest);

    match manifest {
        OciManifest::Image(img) => {
            assert_eq!(img.schema_version, 2);
            assert!(
                !img.layers.is_empty(),
                "Manifest should have at least one layer"
            );
            println!(
                "Manifest has {} layers, config digest: {}",
                img.layers.len(),
                img.config.digest
            );
        }
        _ => panic!("Expected single-platform image manifest"),
    }

    println!("End-to-end push→pull through proxy succeeded!");
}

/// OCI indexes must pass through the manager proxy to the embedded local
/// registry. `alien dev release` publishes one whenever a worker has multiple
/// Linux targets.
#[tokio::test]
async fn test_proxy_push_image_index() {
    let s = setup().await;
    let index = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [{
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "size": 7143,
            "digest": "sha256:e4c58958181a5925816faa528ce959e487632f4cfd192f8132f71b32df2744b4",
            "platform": {
                "architecture": "amd64",
                "os": "linux"
            }
        }]
    });

    let response = reqwest::Client::new()
        .put(format!(
            "{}/v2/artifacts/proxy-index/manifests/latest",
            s.manager_url
        ))
        .bearer_auth(&s.admin_token)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/vnd.oci.image.index.v1+json",
        )
        .json(&index)
        .send()
        .await
        .expect("image index request should reach the manager");
    let status = response.status();
    let body = response
        .text()
        .await
        .expect("image index response body should be readable");

    assert_eq!(status, reqwest::StatusCode::CREATED, "{body}");
}

/// End-to-end: push a large, poorly-compressible layer through the local
/// registry proxy. This catches body-size limits in the proxy path while
/// staying fully local.
#[tokio::test]
async fn test_proxy_push_large_layer() {
    let s = setup().await;
    push_large_layer(
        &s.manager_url,
        "artifacts/proxy-large-layer",
        s.admin_token.clone(),
        dockdash::ClientProtocol::Http,
    )
    .await;
}

/// Manual diagnostic for externally running manager instances. This is useful
/// for local HTTPS/ngrok paths that are not part of the normal test harness.
///
/// Required env:
/// - `ALIEN_REGISTRY_PROXY_TEST_URL`
/// - `ALIEN_REGISTRY_PROXY_TEST_TOKEN`
/// - `ALIEN_REGISTRY_PROXY_TEST_REPO`
#[tokio::test]
#[ignore]
async fn test_external_proxy_push_large_layer() {
    let manager_url = std::env::var("ALIEN_REGISTRY_PROXY_TEST_URL")
        .expect("ALIEN_REGISTRY_PROXY_TEST_URL is required");
    let token = std::env::var("ALIEN_REGISTRY_PROXY_TEST_TOKEN")
        .expect("ALIEN_REGISTRY_PROXY_TEST_TOKEN is required");
    let repo = std::env::var("ALIEN_REGISTRY_PROXY_TEST_REPO")
        .expect("ALIEN_REGISTRY_PROXY_TEST_REPO is required");
    let protocol = match manager_url.as_str() {
        url if url.starts_with("https://") => dockdash::ClientProtocol::Https,
        _ => dockdash::ClientProtocol::Http,
    };

    push_large_layer(&manager_url, &repo, token, protocol).await;
}

async fn push_large_layer(
    manager_url: &str,
    repo: &str,
    token: String,
    protocol: dockdash::ClientProtocol,
) {
    let content = deterministic_bytes(34 * 1024 * 1024);

    let layer = dockdash::Layer::builder()
        .unwrap()
        .data("app/large.bin", &content, None)
        .unwrap()
        .build()
        .await
        .unwrap();

    let temp_dir = tempfile::tempdir().unwrap();
    let manager_host = manager_url
        .strip_prefix("http://")
        .or_else(|| manager_url.strip_prefix("https://"))
        .unwrap_or(manager_url);
    let proxy_image_name = format!("{}/{}:v1", manager_host.trim_end_matches('/'), repo);
    let output_file = temp_dir.path().join("proxy-large-layer.oci.tar");

    let (image, _) = dockdash::Image::builder()
        .platform("linux", &dockdash::Arch::Amd64)
        .layer(layer)
        .cmd(vec!["cat".to_string(), "/app/large.bin".to_string()])
        .output_to(output_file)
        .output_name_and_tag(&proxy_image_name)
        .build()
        .await
        .unwrap();

    let push_opts = dockdash::PushOptions {
        auth: dockdash::RegistryAuth::Basic("admin".to_string(), token),
        protocol,
        ..Default::default()
    };

    image
        .push(&proxy_image_name, &push_opts)
        .await
        .expect("Large layer push through local proxy should succeed");
}

fn deterministic_bytes(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// The route authorizes before it provisions, and names only a repository its proxy can route.
#[tokio::test]
async fn image_repository_provisioning_authorizes_first_and_serves_only_cloud_registries() {
    let s = setup().await;
    let client = reqwest::Client::new();
    let provision = |token: &str, platform: &str| {
        client
            .post(format!("{}/v1/image-repositories", s.manager_url))
            .header("Authorization", format!("Bearer {token}"))
            .json(&serde_json::json!({ "projectId": "default", "platform": platform }))
            .send()
    };

    let expect_error = |status: u16, code: &'static str, reason: &'static str| {
        move |resp: reqwest::Response| async move {
            assert_eq!(resp.status(), status);
            let body: serde_json::Value = resp.json().await.unwrap();
            assert_eq!(body["code"], code, "{body}");
            assert!(body.to_string().contains(reason), "{body}");
        }
    };

    expect_error(403, "FORBIDDEN", "cannot provision")(
        provision(&s.deployment_token, "aws").await.unwrap(),
    )
    .await;

    // The local registry names repositories off its proxy route, so a name returned for it could
    // not be pushed to.
    expect_error(400, "BAD_REQUEST", "cloud registries only")(
        provision(&s.admin_token, "local").await.unwrap(),
    )
    .await;

    // A missing binding is the manager's configuration, not the caller's request, so it surfaces
    // as a sanitized server error rather than a 400 blaming the caller.
    expect_error(500, "GENERIC_ERROR", "Internal server error")(
        provision(&s.admin_token, "aws").await.unwrap(),
    )
    .await;
}

/// A release naming another project's repository does not let its deployment pull it.
#[tokio::test]
async fn worker_release_cannot_open_another_projects_proxy_repository() {
    let repository = "artifacts/default-other";
    let s = setup_with_repository(repository, true).await;
    let client = reqwest::Client::new();
    let url = format!("{}/v2/{repository}/manifests/v1", s.manager_url);

    let admin = client
        .get(&url)
        .bearer_auth(&s.admin_token)
        .send()
        .await
        .expect("admin manifest request should finish");
    assert_eq!(admin.status(), reqwest::StatusCode::OK);

    let deployment = client
        .get(&url)
        .bearer_auth(&s.deployment_token)
        .send()
        .await
        .expect("deployment manifest request should finish");
    assert_eq!(deployment.status(), reqwest::StatusCode::FORBIDDEN);
    let body: serde_json::Value = deployment.json().await.expect("OCI error response");
    assert_eq!(body["errors"][0]["code"], "DENIED");
}

/// A refused pull leaves a WARN line naming who asked, for which repository and project, and why.
/// Without it a pull refused after a release is invisible in the manager's logs: the machine or
/// worker that cannot pull reports a crash loop or an access error of its own.
#[tokio::test]
async fn a_refused_pull_is_logged_with_the_caller_and_the_reason() {
    let logs = captured_logs();
    let repository = "artifacts/default-refusal-log";
    let s = setup_with_repository(repository, true).await;
    let response = reqwest::Client::new()
        .get(format!("{}/v2/{repository}/manifests/v1", s.manager_url))
        .bearer_auth(&s.deployment_token)
        .send()
        .await
        .expect("deployment manifest request should finish");
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);

    let logs = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    let line = logs
        .lines()
        .find(|line| {
            line.contains("Refused a registry proxy request")
                && line.contains(&format!("repository={repository}"))
        })
        .unwrap_or_else(|| panic!("no refusal line for {repository} in:\n{logs}"));
    assert!(line.contains("WARN"), "{line}");
    assert!(line.contains("operation=\"pull\""), "{line}");
    assert!(line.contains("subject_kind=\"service-account\""), "{line}");
    assert!(
        line.contains(&s.deployment_id),
        "the caller's scope: {line}"
    );
    assert!(line.contains("status=403"), "{line}");
    assert!(
        line.contains("reason="),
        "the reason the client was given: {line}"
    );
    assert!(
        !line.contains(&s.deployment_token),
        "the bearer token must never be logged: {line}"
    );
}
