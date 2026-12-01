//! A signed-in user's OAuth token is billed to the target project through
//! `x-goog-user-project`; no other identity sends it.

use alien_core::GcpImpersonationConfig;
use alien_gcp_clients::{
    secret_manager::{SecretManagerApi, SecretManagerClient},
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
    assert_eq!(with["quotaProjectId"], "p");
}

#[tokio::test]
async fn a_403_keeps_googles_message() {
    let server = MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.method(GET)
                .path("/projects/target-project/secrets/s/versions/latest:access");
            then.status(403).json_body(serde_json::json!({
                "error": {
                    "code": 403,
                    "message": "Cloud Pub/Sub API has not been used in project 123 before or it is disabled.",
                    "status": "PERMISSION_DENIED",
                    "errors": [{"message": "disabled", "domain": "usageLimits", "reason": "accessNotConfigured"}]
                }
            }));
        })
        .await;

    let error = SecretManagerClient::new(reqwest::Client::new(), config(&server, token(None)))
        .access_secret_version("s/versions/latest".into())
        .await
        .expect_err("403 is an error");
    assert!(
        error.to_string().contains("project 123"),
        "message dropped: {error}"
    );
}
