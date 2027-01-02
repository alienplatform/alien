//! Credentials that every client in the process shares.
//!
//! An application opens a handle per storage, queue, key-value store or vault, and may open many
//! at once. Each would otherwise ask the credential source on its own: a burst of parallel
//! operations became a burst of metadata requests, and one lost request failed one operation.
//! Here the source is asked once for everybody, and its answer is kept until shortly before it
//! expires.

use crate::aws::credential_provider::{
    cached_credentials_from_resolved, now_secs, CachedCredentials, REFRESH_BUFFER_SECS,
};
use crate::aws::load_refreshable_credentials;
use alien_client_core::{ErrorData, Result};
use alien_core::{AwsClientConfig, AwsCredentials};
use alien_error::{Context, IntoAlienError};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

/// How long to wait before asking again when a renewal brought nothing newer. The credentials
/// still work meanwhile.
const RENEWAL_PAUSE_SECS: u64 = 10;

static CREDENTIALS: LazyLock<Mutex<HashMap<String, Arc<Shared<CachedCredentials>>>>> =
    LazyLock::new(Default::default);
static FACTS: LazyLock<Mutex<HashMap<String, Arc<Shared<String>>>>> =
    LazyLock::new(Default::default);

/// A value that one caller loads while the others wait for its result.
struct Shared<T> {
    last: Mutex<Option<Result<T>>>,
    loading: tokio::sync::Mutex<()>,
    /// Counts finished loads, so that a caller knows whether one ended while it waited.
    finished: AtomicU64,
}

impl<T> Default for Shared<T> {
    fn default() -> Self {
        Self {
            last: Mutex::new(None),
            loading: tokio::sync::Mutex::new(()),
            finished: AtomicU64::new(0),
        }
    }
}

impl<T: Clone> Shared<T> {
    fn value(&self) -> Option<T> {
        self.last.lock().unwrap().clone()?.ok()
    }

    /// The kept value while it is `fresh`, else the result of one load. While another caller
    /// loads, a kept value that still `works` is returned at once. Callers that had to wait for
    /// that load get its result too, a failure included: they don't each ask again.
    async fn get(
        &self,
        fresh: impl Fn(&T) -> bool,
        works: impl Fn(&T) -> bool,
        load: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let finished = self.finished.load(Ordering::Acquire);
        if let Some(value) = self.value().filter(&fresh) {
            return Ok(value);
        }
        let _guard = match self.loading.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                if let Some(value) = self.value().filter(&works) {
                    return Ok(value);
                }
                self.loading.lock().await
            }
        };
        if self.finished.load(Ordering::Acquire) != finished {
            if let Some(result) = self.last.lock().unwrap().clone() {
                return result;
            }
        }
        let result = load.await;
        *self.last.lock().unwrap() = Some(result.clone());
        self.finished.fetch_add(1, Ordering::Release);
        result
    }
}

/// The credentials of a refreshable source, loaded at most once at a time in this process.
pub(crate) async fn shared_credentials(config: &AwsClientConfig) -> Result<CachedCredentials> {
    shared_credentials_from(config, load_refreshable_credentials(config)).await
}

/// As [`shared_credentials`], with another way to `load` them from the same source.
pub(crate) async fn shared_credentials_from(
    config: &AwsClientConfig,
    load: impl Future<Output = Result<AwsCredentials>>,
) -> Result<CachedCredentials> {
    // The AWS CLI keeps its own cache, and its user may sign in again at any time.
    if matches!(config.credentials, AwsCredentials::Profile { .. }) {
        return cached_credentials_from_resolved(&load.await?);
    }
    let shared = {
        let mut sources = CREDENTIALS.lock().unwrap();
        // A process that assumes many identities must not keep those nobody uses any more.
        let now = now_secs();
        sources.retain(|_, source| {
            Arc::strong_count(source) > 1
                || source.value().is_some_and(|kept| now < kept.expires_at)
        });
        sources.entry(source_key(config)?).or_default().clone()
    };
    let load = async {
        let loaded = load
            .await
            .and_then(|credentials| cached_credentials_from_resolved(&credentials));
        let retry_at = now_secs() + RENEWAL_PAUSE_SECS;
        match (loaded, shared.value()) {
            (Ok(loaded), _) => Ok(loaded.not_again_before(retry_at)),
            // A failed renewal must not fail requests that the kept credentials can still sign.
            (Err(error), Some(kept)) if works(&kept) => {
                tracing::warn!(%error, "AWS credentials weren't renewed; using the current ones");
                Ok(kept.not_again_before(retry_at))
            }
            (Err(error), _) => Err(error),
        }
    };
    shared.get(fresh, works, load).await
}

/// Not yet due for renewal, or still valid and asked for a moment ago.
fn fresh(credentials: &CachedCredentials) -> bool {
    let now = now_secs();
    now + REFRESH_BUFFER_SECS < credentials.expires_at
        || (now < credentials.retry_at && works(credentials))
}

/// Requests can still be signed with them.
fn works(credentials: &CachedCredentials) -> bool {
    now_secs() < credentials.expires_at
}

/// A fact about the process's surroundings that never changes, such as its region.
pub(crate) async fn shared_fact(
    key: String,
    load: impl Future<Output = Result<String>>,
) -> Result<String> {
    let shared = FACTS.lock().unwrap().entry(key).or_default().clone();
    shared.get(|_| true, |_| true, load).await
}

/// What tells one credential source from another.
pub(crate) fn source_key(config: &AwsClientConfig) -> Result<String> {
    // The metadata endpoints answer the same whatever the region. A token exchange goes to the
    // region's STS, or to its override.
    let exchange = match &config.credentials {
        AwsCredentials::WebIdentity { .. } => Some((
            &config.region,
            config
                .service_overrides
                .as_ref()
                .and_then(|overrides| overrides.endpoints.get("sts")),
        )),
        _ => None,
    };
    serde_json::to_string(&(&config.credentials, exchange))
        .into_alien_error()
        .context(ErrorData::InvalidClientConfig {
            message: "Failed to identify the AWS credential source".to_string(),
            errors: None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_error::AlienError;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    /// A source of its own for each test: the kept credentials belong to the whole process.
    fn source(name: &str) -> AwsClientConfig {
        AwsClientConfig {
            account_id: "123456789012".to_string(),
            region: "us-east-1".to_string(),
            credentials: AwsCredentials::Imds {
                endpoint: Some(format!("http://{name}.invalid")),
            },
            service_overrides: None,
        }
    }

    fn session(access_key_id: &str, lasts_secs: i64) -> AwsCredentials {
        AwsCredentials::SessionCredentials {
            access_key_id: access_key_id.to_string(),
            secret_access_key: "secret".to_string(),
            session_token: "session".to_string(),
            expires_at: (chrono::Utc::now() + chrono::Duration::seconds(lasts_secs)).to_rfc3339(),
        }
    }

    fn access_key_id(credentials: CachedCredentials) -> String {
        match credentials.into_session().expect("session") {
            AwsCredentials::SessionCredentials { access_key_id, .. } => access_key_id,
            _ => unreachable!("into_session returns session credentials"),
        }
    }

    fn unavailable() -> AlienError<ErrorData> {
        AlienError::new(ErrorData::RemoteServiceUnavailable {
            message: "metadata is away".to_string(),
        })
    }

    #[tokio::test]
    async fn waiting_callers_share_one_answer_and_one_failure() {
        for fails in [false, true] {
            let source = source(&format!("waiting-{fails}"));
            let loads = AtomicUsize::new(0);
            let ask = || {
                shared_credentials_from(&source, async {
                    loads.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    if fails {
                        Err(unavailable())
                    } else {
                        Ok(session("first", 3600))
                    }
                })
            };
            let (a, b, c) = tokio::join!(ask(), ask(), ask());
            for answer in [a, b, c] {
                assert_eq!(answer.is_err(), fails);
            }
            assert_eq!(loads.load(Ordering::SeqCst), 1);

            // A failure isn't kept: the next caller asks again.
            let _ = ask().await;
            assert_eq!(loads.load(Ordering::SeqCst), if fails { 2 } else { 1 });
        }
    }

    #[tokio::test]
    async fn credentials_are_renewed_before_they_expire() {
        let source = source("renewed");
        let load = |answer| shared_credentials_from(&source, async { answer });

        // Expires within the refresh buffer, and was loaded longer ago than the pause.
        load(Ok(session("old", 60))).await.expect("first");
        end_pause(&source);
        let renewed = load(Ok(session("new", 3600))).await.expect("renewed");

        assert_eq!(access_key_id(renewed), "new");
    }

    #[tokio::test]
    async fn a_failed_renewal_keeps_credentials_that_still_work() {
        let source = source("kept");
        let load = |answer| shared_credentials_from(&source, async { answer });

        load(Ok(session("old", 60))).await.expect("first");
        end_pause(&source);
        let kept = load(Err(unavailable())).await.expect("still valid");
        assert_eq!(access_key_id(kept), "old");

        // Within the pause the source isn't asked again.
        let kept = load(Ok(session("new", 3600))).await.expect("still valid");
        assert_eq!(access_key_id(kept), "old");
    }

    #[tokio::test]
    async fn one_caller_renews_while_the_others_use_credentials_that_still_work() {
        const RENEWAL: Duration = Duration::from_millis(500);
        let source = source("one-renews");
        shared_credentials_from(&source, async { Ok(session("old", 60)) })
            .await
            .expect("first");
        end_pause(&source);

        let loads = AtomicUsize::new(0);
        let ask = || async {
            let started = std::time::Instant::now();
            let kept = shared_credentials_from(&source, async {
                loads.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(RENEWAL).await;
                Err(unavailable())
            })
            .await
            .expect("still valid");
            assert_eq!(access_key_id(kept), "old");
            started.elapsed()
        };
        let (renewing, a, b, c) = tokio::join!(ask(), ask(), ask(), ask());

        assert!(renewing >= RENEWAL, "{renewing:?}");
        for other in [a, b, c] {
            assert!(
                other < RENEWAL / 2,
                "waited {other:?} for another's renewal"
            );
        }
        assert_eq!(loads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_renewal_of_expired_credentials_is_an_error() {
        let source = source("expired");
        let load = |answer| shared_credentials_from(&source, async { answer });

        load(Ok(session("old", -1))).await.expect("first");
        end_pause(&source);
        let error = load(Err(unavailable())).await.err().expect("expired");

        assert!(error.retryable, "{error}");
    }

    #[tokio::test]
    async fn sources_dont_share_credentials() {
        let (one, other) = (source("one"), source("other"));
        let first = shared_credentials_from(&one, async { Ok(session("one", 3600)) });
        let second = shared_credentials_from(&other, async { Ok(session("other", 3600)) });

        assert_eq!(access_key_id(first.await.expect("one")), "one");
        assert_eq!(access_key_id(second.await.expect("other")), "other");
    }

    /// As if `RENEWAL_PAUSE_SECS` had passed since the last load.
    fn end_pause(source: &AwsClientConfig) {
        let key = source_key(source).expect("key");
        let shared = CREDENTIALS.lock().unwrap()[&key].clone();
        let mut last = shared.last.lock().unwrap();
        if let Some(Ok(kept)) = last.as_mut() {
            kept.retry_at = 0;
        }
    }
}
