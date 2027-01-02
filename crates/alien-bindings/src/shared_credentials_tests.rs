//! Many parallel operations in one process, against a stand-in for the instance
//! metadata service and the AWS APIs the bindings call.
//!
//! An application opens a handle per factory call, so each operation here builds its own
//! [`Bindings`], as the language SDKs do.

use crate::traits::MessagePayload;
use crate::Bindings;
use alien_core::ENV_ALIEN_DEPLOYMENT_TYPE;
use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, Method, Uri},
    response::{IntoResponse, Response},
    Router,
};
use object_store::{path::Path as ObjectPath, PutPayload};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinSet};

/// How many operations run at once: reads of 32 objects, as an application with a page of ids does.
const PARALLEL: usize = 32;

#[derive(Default)]
struct Seen {
    /// Connections to the metadata service up to this count are closed without an answer.
    lost_connections: AtomicUsize,
    metadata_connections: AtomicUsize,
    credential_requests: AtomicUsize,
    identity_requests: AtomicUsize,
    messages: AtomicUsize,
    objects: AtomicUsize,
}

#[derive(Clone)]
struct Aws {
    seen: Arc<Seen>,
    /// How long the metadata service takes for its first byte.
    metadata_delay: Duration,
}

async fn metadata(State(aws): State<Aws>, uri: Uri) -> Response {
    tokio::time::sleep(aws.metadata_delay).await;
    match uri.path() {
        "/latest/api/token" => "token".into_response(),
        "/latest/meta-data/iam/security-credentials/" => "app-role".into_response(),
        "/latest/meta-data/iam/security-credentials/app-role" => {
            aws.seen.credential_requests.fetch_add(1, Ordering::SeqCst);
            r#"{"AccessKeyId":"AKIAIMDS","SecretAccessKey":"secret","Token":"session","Expiration":"2099-01-01T00:00:00Z"}"#
                .into_response()
        }
        path => panic!("unexpected metadata path {path}"),
    }
}

async fn api(
    State(aws): State<Aws>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(target) = headers.get("x-amz-target") {
        let target = target.to_str().expect("target header");
        return match target.rsplit('.').next() {
            Some("GetItem") => "{}".into_response(),
            Some("GetParameter") => {
                r#"{"Parameter":{"Name":"app-token","Value":"s3cret"}}"#.into_response()
            }
            _ => panic!("unexpected AWS target {target}"),
        };
    }
    if uri.path().starts_with("/files/") {
        let object_headers = [
            (header::ETAG, "\"1\""),
            (header::LAST_MODIFIED, "Fri, 01 Jan 2027 00:00:00 GMT"),
        ];
        if method == Method::PUT {
            aws.seen.objects.fetch_add(1, Ordering::SeqCst);
            return object_headers.into_response();
        }
        return (object_headers, "hello").into_response();
    }
    let form: HashMap<String, String> = url::form_urlencoded::parse(&body).into_owned().collect();
    match form.get("Action").map(String::as_str) {
        Some("GetCallerIdentity") => {
            aws.seen.identity_requests.fetch_add(1, Ordering::SeqCst);
            "<GetCallerIdentityResponse><GetCallerIdentityResult><Account>123456789012</Account></GetCallerIdentityResult></GetCallerIdentityResponse>".into_response()
        }
        Some("SendMessage") => {
            aws.seen.messages.fetch_add(1, Ordering::SeqCst);
            "<SendMessageResponse><SendMessageResult><MD5OfMessageBody>0</MD5OfMessageBody><MessageId>1</MessageId></SendMessageResult></SendMessageResponse>".into_response()
        }
        action => panic!("unexpected AWS action {action:?} on {uri}"),
    }
}

async fn serve(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
    let address = listener.local_addr().expect("address").to_string();
    tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });
    address
}

/// Starts the stand-in and returns the environment of a container that finds its credentials at
/// the metadata service. The first `lost_connections` connections to that service are closed
/// without an answer.
async fn start(
    metadata_delay: Duration,
    lost_connections: usize,
) -> (HashMap<String, String>, Arc<Seen>) {
    let seen = Arc::new(Seen {
        lost_connections: lost_connections.into(),
        ..Seen::default()
    });
    let aws = Aws {
        seen: seen.clone(),
        metadata_delay,
    };
    let api = serve(Router::new().fallback(api).with_state(aws.clone())).await;
    let metadata = serve(Router::new().fallback(metadata).with_state(aws)).await;

    let front = TcpListener::bind("127.0.0.1:0").await.expect("listen");
    let metadata_endpoint = format!("http://{}", front.local_addr().expect("address"));
    let connections = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = front.accept().await {
            if connections
                .metadata_connections
                .fetch_add(1, Ordering::SeqCst)
                < connections.lost_connections.load(Ordering::SeqCst)
            {
                continue;
            }
            let metadata = metadata.clone();
            tokio::spawn(async move {
                let mut server = tokio::net::TcpStream::connect(metadata)
                    .await
                    .expect("connect to the metadata stand-in");
                // The client may leave first: that isn't a failure of the stand-in.
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });

    let endpoint = format!("http://{api}");
    let overrides = serde_json::json!({
        "sts": endpoint, "sqs": endpoint, "dynamodb": endpoint, "ssm": endpoint,
    });
    let env = [
        (ENV_ALIEN_DEPLOYMENT_TYPE, "aws".to_string()),
        ("AWS_REGION", "us-east-1".to_string()),
        ("AWS_EC2_METADATA_SERVICE_ENDPOINT", metadata_endpoint),
        ("AWS_SERVICE_OVERRIDES_ENDPOINTS", overrides.to_string()),
        (
            "ALIEN_FILES_BINDING",
            serde_json::json!({"service": "s3", "bucketName": "files", "endpoint": endpoint})
                .to_string(),
        ),
        (
            "ALIEN_JOBS_BINDING",
            serde_json::json!({"service": "sqs", "queueUrl": endpoint}).to_string(),
        ),
        (
            "ALIEN_STATE_BINDING",
            serde_json::json!({"service": "dynamodb", "tableName": "state", "region": "us-east-1"})
                .to_string(),
        ),
        (
            "ALIEN_SECRETS_BINDING",
            serde_json::json!({"service": "parameter-store", "vaultPrefix": "app"}).to_string(),
        ),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), value))
    .collect();
    (env, seen)
}

fn open(env: &HashMap<String, String>) -> Bindings {
    Bindings::from_env_map(env.clone()).expect("bindings")
}

/// Saves an object, then sends the message about it.
async fn save_and_send(env: HashMap<String, String>, id: usize) -> crate::Result<()> {
    save(&env, id).await?;
    send(&env, id).await
}

async fn save(env: &HashMap<String, String>, id: usize) -> crate::Result<()> {
    open(env)
        .storage("files")
        .await?
        .put(
            &ObjectPath::from(format!("object-{id}")),
            PutPayload::from_static(b"hello"),
        )
        .await
        .expect("put");
    Ok(())
}

async fn send(env: &HashMap<String, String>, id: usize) -> crate::Result<()> {
    open(env)
        .queue("jobs")
        .await?
        .send(MessagePayload::Text(format!("object-{id}")))
        .await
}

async fn read_everything(env: HashMap<String, String>, id: usize) -> crate::Result<()> {
    let object = open(&env)
        .storage("files")
        .await?
        .get(&ObjectPath::from(format!("object-{id}")))
        .await
        .expect("get")
        .bytes()
        .await
        .expect("body");
    assert_eq!(object.as_ref(), b"hello");
    assert!(open(&env)
        .kv("state")
        .await?
        .get(&format!("key-{id}"))
        .await?
        .is_none());
    let secret = open(&env)
        .vault("secrets")
        .await?
        .get_secret("token")
        .await?;
    assert_eq!(secret, "s3cret");
    Ok(())
}

/// Runs both at once, `PARALLEL` times, and returns what failed.
async fn run_in_parallel(env: &HashMap<String, String>) -> Vec<crate::error::Error> {
    let mut tasks = JoinSet::new();
    for id in 0..PARALLEL {
        tasks.spawn(save_and_send(env.clone(), id));
        tasks.spawn(read_everything(env.clone(), id));
    }
    tasks
        .join_all()
        .await
        .into_iter()
        .filter_map(Result::err)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_operations_of_every_binding_ask_for_credentials_once() {
    let (env, seen) = start(Duration::ZERO, 0).await;

    let failures = run_in_parallel(&env).await;

    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(seen.messages.load(Ordering::SeqCst), PARALLEL);
    assert_eq!(
        seen.credential_requests.load(Ordering::SeqCst),
        1,
        "every binding of every handle shares one request for credentials"
    );
    assert_eq!(seen.identity_requests.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_metadata_service_fails_no_operation() {
    let (env, seen) = start(Duration::from_millis(700), 0).await;

    let failures = run_in_parallel(&env).await;

    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(seen.messages.load(Ordering::SeqCst), PARALLEL);
    assert_eq!(seen.credential_requests.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_object_gets_its_message_when_the_first_request_for_credentials_is_lost() {
    let (env, seen) = start(Duration::ZERO, 1).await;

    let failures = run_in_parallel(&env).await;

    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(seen.objects.load(Ordering::SeqCst), PARALLEL);
    assert_eq!(
        seen.messages.load(Ordering::SeqCst),
        PARALLEL,
        "each saved object has its message"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_metadata_service_that_stays_away_is_an_error_the_application_may_retry() {
    let (env, seen) = start(Duration::ZERO, usize::MAX).await;

    let failures = run_in_parallel(&env).await;

    assert_eq!(failures.len(), 2 * PARALLEL);
    for failure in &failures {
        assert!(failure.retryable, "{failure}");
    }
    let connections = seen.metadata_connections.load(Ordering::SeqCst);
    assert!(
        connections < PARALLEL,
        "waiting callers share one failure instead of asking one after the other: {connections}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_follows_its_saved_object_when_the_metadata_service_goes_away_in_between() {
    let (env, seen) = start(Duration::ZERO, 0).await;

    save(&env, 1).await.expect("save");
    seen.lost_connections.store(usize::MAX, Ordering::SeqCst);
    send(&env, 1).await.expect("send");

    assert_eq!(seen.objects.load(Ordering::SeqCst), 1);
    assert_eq!(seen.messages.load(Ordering::SeqCst), 1);
}
