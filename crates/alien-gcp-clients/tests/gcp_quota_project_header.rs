//! A signed-in user's OAuth token is billed to the target project through
//! `x-goog-user-project`; no other identity sends it, and the bootstrap APIs never do.

use alien_core::GcpImpersonationConfig;
use alien_gcp_clients::{
    secret_manager::{SecretManagerApi, SecretManagerClient},
    ComputeApi, ComputeClient, PubSubApi, PubSubClient, ResourceManagerApi, ResourceManagerClient, ServiceUsageApi,
    ServiceUsageClient,
    GcpClientConfig, GcpClientConfigExt, GcpCredentials, ServiceOverrides,
};
use httpmock::prelude::*;
use std::collections::HashMap;

fn config(server: &MockServer, credentials: GcpCredentials) -> GcpClientConfig {
    GcpClientConfig {
        project_id: "target-project".into(),
        region: "us-central1".into(),
        credentials,
        service_overrides: Some(ServiceOverrides {
            endpoints: HashMap::from([("secretmanager".into(), server.base_url())]),
        }),
        project_number: None,
    }
}

fn token(quota_project_id: Option<&str>) -> GcpCredentials {
    GcpCredentials::AccessToken {
        token: "user-token".into(),
        quota_project_id: quota_project_id.map(str::to_string),
    }
}

async fn read_secret(server: &MockServer, credentials: GcpCredentials) {
    SecretManagerClient::new(reqwest::Client::new(), config(server, credentials))
        .access_secret_version("s/versions/latest".into())
        .await
        .expect("request succeeds");
}

fn ok_answer(then: httpmock::Then) {
    then.status(200)
        .json_body(serde_json::json!({"name": "n", "payload": {"data": "YQ=="}}));
}

#[tokio::test]
async fn a_user_token_with_a_quota_project_sends_the_header() {
    let server = MockServer::start_async().await;
    let mock = server
        .mock_async(|when, then| {
            when.method(GET)
                .path("/projects/target-project/secrets/s/versions/latest:access")
                .header("x-goog-user-project", "customer-project")
                .header("authorization", "Bearer user-token");
            ok_answer(then);
        })
        .await;

    read_secret(&server, token(Some("customer-project"))).await;
    mock.assert_async().await;
}

#[tokio::test]
async fn a_plain_access_token_sends_no_header() {
    let server = MockServer::start_async().await;
    let mock = server
        .mock_async(|when, then| {
            when.method(GET)
                .path("/projects/target-project/secrets/s/versions/latest:access")
                .matches(|request| {
                    request.headers.as_ref().is_none_or(|headers| {
                        headers
                            .iter()
                            .all(|(name, _)| !name.eq_ignore_ascii_case("x-goog-user-project"))
                    })
                });
            ok_answer(then);
        })
        .await;

    read_secret(&server, token(None)).await;
    mock.assert_async().await;
}

#[test]
fn only_a_user_access_token_has_a_quota_project() {
    let server = MockServer::start();
    assert_eq!(
        config(&server, token(Some("p")))
            .quota_project_id()
            .as_deref(),
        Some("p")
    );
    assert_eq!(config(&server, token(None)).quota_project_id(), None);
    assert_eq!(
        config(&server, GcpCredentials::ServiceMetadata).quota_project_id(),
        None
    );
    assert_eq!(
        config(
            &server,
            GcpCredentials::ServiceAccountKey { json: "{}".into() }
        )
        .quota_project_id(),
        None
    );
}

#[test]
fn an_impersonated_identity_never_inherits_the_source_quota_project() {
    let server = MockServer::start();
    let source = config(&server, token(Some("customer-project")));
    let impersonated = GcpClientConfig {
        credentials: GcpCredentials::ImpersonatedServiceAccount {
            source: Box::new(source),
            config: GcpImpersonationConfig {
                service_account_email: "sa@target-project.iam.gserviceaccount.com".into(),
                scopes: vec![],
                delegates: None,
                lifetime: None,
                target_project_id: None,
                target_region: None,
            },
        },
        ..config(&server, token(None))
    };
    assert_eq!(impersonated.quota_project_id(), None);
}

#[test]
fn a_config_without_the_field_still_reads_and_stays_unchanged_on_write() {
    let old = serde_json::json!({"type": "accessToken", "token": "user-token"});
    let parsed: GcpCredentials = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(parsed, token(None));
    assert_eq!(serde_json::to_value(&parsed).unwrap(), old);

    let with = serde_json::to_value(token(Some("p"))).unwrap();
    assert_eq!(with["quota_project_id"], "p");
}

/// Runs one call against a mock of one API. Asserts the call succeeded and exactly one request
/// reached the mock, then returns whether that request carried `x-goog-user-project`.
async fn sends_quota_header<T, E: std::fmt::Debug>(
    service_key: &str,
    call: impl AsyncFnOnce(GcpClientConfig) -> Result<T, E>,
) -> bool {
    let server = MockServer::start_async().await;
    // The first mock that matches answers, so this one counts the requests with the header.
    let with_header = server
        .mock_async(|when, then| {
            when.any_request()
                .header("x-goog-user-project", "customer-project");
            then.status(200).json_body(serde_json::json!({}));
        })
        .await;
    let any = server
        .mock_async(|when, then| {
            when.any_request();
            then.status(200).json_body(serde_json::json!({}));
        })
        .await;
    let config = GcpClientConfig {
        service_overrides: Some(ServiceOverrides {
            endpoints: HashMap::from([(service_key.to_string(), server.base_url())]),
        }),
        ..config(&server, token(Some("customer-project")))
    };
    let result = call(config).await;
    assert!(result.is_ok(), "{service_key} call failed: {:?}", result.err());
    let with = with_header.hits_async().await;
    let without = any.hits_async().await;
    assert_eq!(with + without, 1, "{service_key}: expected exactly one request");
    with == 1
}

/// Service Usage and Cloud Resource Manager are called before the target project has enabled
/// them (setup turns the other APIs on through them), so they are checked against the OAuth
/// client's project. Every other API is billed to the target project.
#[tokio::test]
async fn bootstrap_apis_send_no_header_and_other_apis_send_it() {
    let http = reqwest::Client::new();

    let service_usage = sends_quota_header("serviceusage", async |config| {
        ServiceUsageClient::new(http.clone(), config)
            .get_service("pubsub.googleapis.com".into())
            .await
    })
    .await;
    assert!(!service_usage, "Service Usage request carried the header");

    let resource_manager = sends_quota_header("resourcemanager", async |config| {
        ResourceManagerClient::new(http.clone(), config)
            .get_project_iam_policy("target-project".into(), None)
            .await
    })
    .await;
    assert!(
        !resource_manager,
        "Cloud Resource Manager request carried the header"
    );

    let pubsub = sends_quota_header("pubsub", async |config| {
        PubSubClient::new(http.clone(), config)
            .get_topic("t".into())
            .await
    })
    .await;
    assert!(pubsub, "Pub/Sub request did not carry the header");

    let compute = sends_quota_header("compute", async |config| {
        ComputeClient::new(http.clone(), config)
            .get_instance("z".into(), "i".into())
            .await
    })
    .await;
    assert!(compute, "Compute request did not carry the header");
}
