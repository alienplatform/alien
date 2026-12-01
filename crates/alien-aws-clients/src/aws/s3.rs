use crate::aws::aws_request_utils::{AwsRequestBuilderExt, AwsRequestSigner, AwsSignConfig};
use crate::aws::credential_provider::AwsCredentialProvider;
use alien_client_core::interceptor::keep_interceptor_failure_final;
use alien_client_core::{ErrorData, Result};
use alien_core::{AWS_SIGNED_UPLOAD_HEADERS, SIGNED_UPLOAD_EXPOSED_HEADERS};
use alien_error::{AlienError, Context, ContextError, IntoAlienError};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bon::Builder;
use form_urlencoded;
use md5;
use quick_xml;
use reqwest::{Client, Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tracing::debug;

#[cfg_attr(feature = "test-utils", mockall::automock)]
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait S3Api: Send + Sync + std::fmt::Debug {
    async fn create_bucket(&self, bucket: &str) -> Result<()>;
    async fn put_bucket_abac_tags(
        &self,
        bucket: &str,
        tags: &HashMap<String, String>,
    ) -> Result<()>;
    /// Returns the bucket's tags, or an empty map when the bucket exists without tags. A missing
    /// bucket is `RemoteResourceNotFound`.
    async fn get_bucket_tagging(&self, bucket: &str) -> Result<HashMap<String, String>>;
    async fn head_bucket(&self, bucket: &str) -> Result<()>;
    async fn get_bucket_versioning(&self, bucket: &str) -> Result<GetBucketVersioningOutput>;
    async fn get_bucket_lifecycle_configuration(
        &self,
        bucket: &str,
    ) -> Result<LifecycleConfiguration>;
    async fn get_bucket_encryption(&self, bucket: &str) -> Result<GetBucketEncryptionOutput>;
    async fn get_public_access_block(&self, bucket: &str)
        -> Result<PublicAccessBlockConfiguration>;
    async fn get_bucket_policy(&self, bucket: &str) -> Result<GetBucketPolicyOutput>;
    async fn get_bucket_acl(&self, bucket: &str) -> Result<GetBucketAclOutput>;
    async fn put_bucket_versioning(&self, bucket: &str, status: VersioningStatus) -> Result<()>;
    /// Makes SSE-KMS with `kms_key_arn` the bucket's default encryption, with an S3 Bucket Key.
    async fn put_bucket_kms_encryption(&self, bucket: &str, kms_key_arn: &str) -> Result<()>;
    /// Replaces the bucket's browser CORS: a read rule (`GET`, `HEAD`) for `read_origins` and
    /// a signed-upload rule (`PUT`) for `upload_origins`. Deletes it when both are empty.
    async fn set_bucket_cors(
        &self,
        bucket: &str,
        read_origins: &[String],
        upload_origins: &[String],
    ) -> Result<()>;

    async fn put_public_access_block(
        &self,
        bucket: &str,
        configuration: PublicAccessBlockConfiguration,
    ) -> Result<()>;
    async fn put_bucket_policy(&self, bucket: &str, policy: &str) -> Result<()>;
    async fn delete_bucket_policy(&self, bucket: &str) -> Result<()>;
    async fn put_bucket_lifecycle_configuration(
        &self,
        bucket: &str,
        configuration: &LifecycleConfiguration,
    ) -> Result<()>;
    async fn delete_bucket_lifecycle(&self, bucket: &str) -> Result<()>;
    async fn list_objects_v2(
        &self,
        bucket: &str,
        prefix: Option<String>,
        continuation_token: Option<String>,
    ) -> Result<ListObjectsV2Output>;
    async fn delete_objects(
        &self,
        bucket: &str,
        objects: &[ObjectIdentifier],
        quiet: bool,
    ) -> Result<DeleteObjectsOutput>;
    async fn empty_bucket(&self, bucket: &str) -> Result<()>;
    async fn list_object_versions(
        &self,
        bucket: &str,
        key_marker: Option<String>,
        version_id_marker: Option<String>,
    ) -> Result<ListVersionsOutput>;
    async fn delete_bucket(&self, bucket: &str) -> Result<()>;
    async fn get_bucket_location(&self, bucket: &str) -> Result<GetBucketLocationOutput>;
    async fn put_object(&self, request: &PutObjectRequest) -> Result<PutObjectOutput>;
    async fn get_object(&self, request: &GetObjectRequest) -> Result<GetObjectOutput>;
    async fn head_object(&self, request: &HeadObjectRequest) -> Result<HeadObjectOutput>;
    async fn put_bucket_notification_configuration(
        &self,
        bucket: &str,
        configuration: &NotificationConfiguration,
    ) -> Result<()>;
    async fn get_bucket_notification_configuration(
        &self,
        bucket: &str,
    ) -> Result<NotificationConfiguration>;
}

// -------------------------------------------------------------------------
// S3 client
// -------------------------------------------------------------------------
#[derive(Debug, Clone)]
pub struct S3Client {
    pub client: Client,
    pub credentials: AwsCredentialProvider,
}

impl S3Client {
    pub fn new(client: Client, credentials: AwsCredentialProvider) -> Self {
        Self {
            client,
            credentials,
        }
    }

    /// Get the region for this S3 client (used by tests)
    pub fn region(&self) -> &str {
        self.credentials.region()
    }

    /// Get the credentials for this S3 client (used by tests)
    pub fn credentials(&self) -> aws_credential_types::Credentials {
        self.credentials.get_credentials()
    }

    fn sign_config(&self) -> AwsSignConfig {
        AwsSignConfig {
            service_name: "s3".into(),
            region: self.credentials.region().to_string(),
            credentials: self.credentials.get_credentials(),
            signing_region: None,
            interceptors: self.credentials.interceptors().clone(),
        }
    }

    /// For a call whose body is an object's bytes, which interceptors are never offered.
    fn object_sign_config(&self) -> AwsSignConfig {
        AwsSignConfig {
            interceptors: self.credentials.interceptors().for_object_payload(),
            ..self.sign_config()
        }
    }

    /// Encode an S3 object key for use in a URL path.
    /// Unlike form encoding, this preserves `/` characters but encodes other special characters.
    fn encode_key(key: &str) -> String {
        key.split('/')
            .map(|segment| form_urlencoded::byte_serialize(segment.as_bytes()).collect::<String>())
            .collect::<Vec<_>>()
            .join("/")
    }

    fn escape_xml(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    fn bucket_tagging_xml(tags: &HashMap<String, String>) -> String {
        let mut sorted_tags = tags.iter().collect::<Vec<_>>();
        sorted_tags.sort_by(|(left_key, _), (right_key, _)| left_key.cmp(right_key));

        let mut xml = String::from("<Tagging><TagSet>");
        for (key, value) in sorted_tags {
            xml.push_str("<Tag><Key>");
            xml.push_str(&Self::escape_xml(key));
            xml.push_str("</Key><Value>");
            xml.push_str(&Self::escape_xml(value));
            xml.push_str("</Value></Tag>");
        }
        xml.push_str("</TagSet></Tagging>");
        xml
    }

    fn host(&self, bucket: &str) -> String {
        if let Some(override_url) = self.credentials.get_service_endpoint_option("s3") {
            // For override URLs, we use the bucket as a path component instead of subdomain
            // This is common for local S3-compatible services like LocalStack
            override_url.trim_end_matches('/').to_string()
        } else {
            format!("{}.s3.{}.amazonaws.com", bucket, self.credentials.region())
        }
    }

    fn url(&self, bucket: &str, path: &str) -> String {
        if let Some(override_url) = self.credentials.get_service_endpoint_option("s3") {
            format!("{}/{}{}", override_url.trim_end_matches('/'), bucket, path)
        } else {
            format!(
                "https://{}.s3.{}.amazonaws.com{}",
                bucket,
                self.credentials.region(),
                path
            )
        }
    }

    async fn request_no_body(
        &self,
        method: Method,
        url: String,
        host_header: String,
        operation: &str,
        resource: &str,
    ) -> Result<()> {
        self.credentials.ensure_fresh().await?;
        let builder = self
            .client
            .request(method, &url)
            .host(&host_header)
            .content_sha256("");

        let result =
            crate::aws::aws_request_utils::sign_send_no_response(builder, &self.sign_config())
                .await;

        Self::map_result(result, operation, resource)
    }

    async fn request_xml<T: DeserializeOwned + Send + 'static>(
        &self,
        method: Method,
        url: String,
        host_header: String,
        body: String,
        operation: &str,
        resource: &str,
    ) -> Result<T> {
        self.credentials.ensure_fresh().await?;
        let builder = self
            .client
            .request(method, &url)
            .host(&host_header)
            .content_type_xml()
            .content_sha256(&body)
            .body(body);

        let result =
            crate::aws::aws_request_utils::sign_send_xml(builder, &self.sign_config()).await;

        Self::map_result(result, operation, resource)
    }

    async fn request_text(
        &self,
        method: Method,
        url: String,
        host_header: String,
        operation: &str,
        resource: &str,
    ) -> Result<String> {
        let (status, body) = self
            .send_for_text(method, &url, host_header, operation, resource)
            .await?;
        let body = body.unwrap_or_default();
        if !status.is_success() {
            return Err(Self::response_error(status, body, url, operation, resource));
        }
        Ok(body)
    }

    /// Sends a body-less request and returns the status and body, whatever the status. The
    /// body is `None` when it could not be read.
    async fn send_for_text(
        &self,
        method: Method,
        url: &str,
        host_header: String,
        operation: &str,
        resource: &str,
    ) -> Result<(StatusCode, Option<String>)> {
        self.credentials.ensure_fresh().await?;
        let builder = self
            .client
            .request(method, url)
            .host(&host_header)
            .content_sha256("");

        let response = keep_interceptor_failure_final(
            builder
                .sign_aws_request(&self.sign_config())?
                .with_retry()
                .send_raw()
                .await
                .context(ErrorData::HttpRequestFailed {
                    message: format!("{} request failed for '{}'", operation, resource),
                }),
        )?;

        let status = response.status();
        let body = response.text().await.ok();
        Ok((status, body))
    }

    fn response_error(
        status: StatusCode,
        body: String,
        url: String,
        operation: &str,
        resource: &str,
    ) -> AlienError<ErrorData> {
        if let Some(mapped) = Self::map_s3_error(status, &body, operation, resource) {
            let error = AlienError::new(ErrorData::HttpResponseError {
                message: format!("{} failed: {}", operation, body),
                url,
                http_status: status.as_u16(),
                http_request_text: None,
                http_response_text: Some(body.clone()),
            });
            return Self::with_mapped_error(error, status, &body, mapped);
        }

        AlienError::new(ErrorData::HttpResponseError {
            message: format!("{} failed with status: {}", operation, status),
            url,
            http_status: status.as_u16(),
            http_request_text: None,
            http_response_text: Some(body),
        })
    }

    fn map_result<T>(result: Result<T>, operation: &str, resource_name: &str) -> Result<T> {
        match result {
            Ok(v) => Ok(v),
            Err(e) => {
                if let Some(ErrorData::HttpResponseError {
                    http_status,
                    http_response_text: Some(ref text),
                    ..
                }) = &e.error
                {
                    let status = StatusCode::from_u16(*http_status)
                        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                    if let Some(mapped) = Self::map_s3_error(status, text, operation, resource_name)
                    {
                        let text = text.clone();
                        Err(Self::with_mapped_error(e, status, &text, mapped))
                    } else {
                        // Couldn't parse S3 error, use original error
                        Err(e)
                    }
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Adds the mapped error to a failed response. A denial also keeps S3's message, which names
    /// the denied action and the caller, so a warning can show it.
    fn with_mapped_error(
        error: AlienError<ErrorData>,
        status: StatusCode,
        body: &str,
        mapped: ErrorData,
    ) -> AlienError<ErrorData> {
        let rejection = matches!(mapped, ErrorData::RemoteAccessDenied { .. })
            .then(|| quick_xml::de::from_str::<S3ErrorResponse>(body).ok())
            .flatten();
        match rejection {
            Some(rejection) => error
                .context(ErrorData::RemoteRequestRejected {
                    service: "S3".into(),
                    http_status: status.as_u16(),
                    provider_code: rejection.code,
                    message: rejection.message,
                })
                .context(mapped),
            None => error.context(mapped),
        }
    }

    fn map_s3_error(
        status: StatusCode,
        body: &str,
        _operation: &str,
        resource_name: &str,
    ) -> Option<ErrorData> {
        // Handle empty response bodies for specific status codes
        if body.trim().is_empty() {
            return match status {
                StatusCode::NOT_FOUND => Some(ErrorData::RemoteResourceNotFound {
                    resource_type: "Bucket".into(),
                    resource_name: resource_name.into(),
                }),
                StatusCode::CONFLICT => Some(ErrorData::RemoteResourceConflict {
                    message: "Resource conflict".into(),
                    resource_type: "Bucket".into(),
                    resource_name: resource_name.into(),
                }),
                StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => {
                    Some(ErrorData::RemoteAccessDenied {
                        resource_type: "Bucket".into(),
                        resource_name: resource_name.into(),
                        message: "permission denied".to_string(),
                    })
                }
                StatusCode::TOO_MANY_REQUESTS => Some(ErrorData::RateLimitExceeded {
                    message: "Too many requests".into(),
                }),
                StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::BAD_GATEWAY
                | StatusCode::GATEWAY_TIMEOUT => Some(ErrorData::RemoteServiceUnavailable {
                    message: "Service unavailable".into(),
                }),
                _ => None, // Let the original error be used
            };
        }

        // Try to parse S3 error xml: <Error><Code>...</Code><Message>...</Message></Error>
        let parsed: std::result::Result<S3ErrorResponse, _> = quick_xml::de::from_str(body);
        let (code, message) = match parsed {
            Ok(e) => (e.code, e.message),
            Err(_) => {
                // If we can't parse the response, fall back to status code mapping
                let default_message = "Unknown error".to_string();
                return match status {
                    StatusCode::NOT_FOUND => Some(ErrorData::RemoteResourceNotFound {
                        resource_type: "Bucket".into(),
                        resource_name: resource_name.into(),
                    }),
                    StatusCode::CONFLICT => Some(ErrorData::RemoteResourceConflict {
                        message: default_message,
                        resource_type: "Bucket".into(),
                        resource_name: resource_name.into(),
                    }),
                    StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => {
                        Some(ErrorData::RemoteAccessDenied {
                            resource_type: "Bucket".into(),
                            resource_name: resource_name.into(),
                            message: "permission denied".to_string(),
                        })
                    }
                    StatusCode::TOO_MANY_REQUESTS => Some(ErrorData::RateLimitExceeded {
                        message: default_message,
                    }),
                    StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::GATEWAY_TIMEOUT => Some(ErrorData::RemoteServiceUnavailable {
                        message: default_message,
                    }),
                    _ => None, // Let the original error be used
                };
            }
        };

        Some(match code.as_str() {
            "NoSuchBucket" | "NoSuchKey" | "NoSuchUpload" | "NoSuchVersion" => {
                ErrorData::RemoteResourceNotFound {
                    resource_type: "Bucket".into(),
                    resource_name: resource_name.into(),
                }
            }
            "BucketAlreadyExists" | "BucketAlreadyOwnedByYou" => {
                ErrorData::RemoteResourceConflict {
                    message,
                    resource_type: "Bucket".into(),
                    resource_name: resource_name.into(),
                }
            }
            "AccessDenied"
            | "AllAccessDisabled"
            | "InvalidAccessKeyId"
            | "SignatureDoesNotMatch" => ErrorData::RemoteAccessDenied {
                resource_type: "Bucket".into(),
                resource_name: resource_name.into(),
                message: "permission denied".to_string(),
            },
            "SlowDown" => ErrorData::RateLimitExceeded { message },
            "ServiceUnavailable" | "InternalError" => {
                ErrorData::RemoteServiceUnavailable { message }
            }
            _ => match status {
                StatusCode::NOT_FOUND => ErrorData::RemoteResourceNotFound {
                    resource_type: "Bucket".into(),
                    resource_name: resource_name.into(),
                },
                StatusCode::CONFLICT => ErrorData::RemoteResourceConflict {
                    message,
                    resource_type: "Bucket".into(),
                    resource_name: resource_name.into(),
                },
                StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => ErrorData::RemoteAccessDenied {
                    resource_type: "Bucket".into(),
                    resource_name: resource_name.into(),
                    message: "permission denied".to_string(),
                },
                StatusCode::TOO_MANY_REQUESTS => ErrorData::RateLimitExceeded { message },
                StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::BAD_GATEWAY
                | StatusCode::GATEWAY_TIMEOUT => ErrorData::RemoteServiceUnavailable { message },
                // Any other code is S3 rejecting the request (e.g. `InvalidArgument` for a
                // lifecycle rule with `Days` 0). S3's `Message` describes the problem without
                // echoing submitted values (those go in separate elements such as
                // `ArgumentValue`), so it is shown to users. The raw request and response stay
                // in the internal transport error this wraps.
                _ => ErrorData::RemoteRequestRejected {
                    service: "S3".into(),
                    http_status: status.as_u16(),
                    provider_code: code.clone(),
                    message,
                },
            },
        })
    }

    async fn list_object_versions(
        &self,
        bucket: &str,
        key_marker: Option<String>,
        version_id_marker: Option<String>,
    ) -> Result<ListVersionsOutput> {
        let host = self.host(bucket);
        let mut url = self.url(bucket, "?versions");
        if let Some(k) = key_marker {
            url.push_str(&format!(
                "&key-marker={}",
                form_urlencoded::byte_serialize(k.as_bytes()).collect::<String>()
            ));
        }
        if let Some(v) = version_id_marker {
            url.push_str(&format!(
                "&version-id-marker={}",
                form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()
            ));
        }
        url.push_str("&max-keys=1000");
        self.request_xml(
            Method::GET,
            url,
            host,
            String::new(),
            "ListObjectVersions",
            bucket,
        )
        .await
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl S3Api for S3Client {
    async fn create_bucket(&self, bucket: &str) -> Result<()> {
        let host = self.host(bucket);
        let body = if self.credentials.region() != "us-east-1" {
            Some(format!("<CreateBucketConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><LocationConstraint>{}</LocationConstraint></CreateBucketConfiguration>", self.credentials.region()))
        } else {
            None
        };

        // Build the request – include the XML body & headers only when necessary.
        let url = self.url(bucket, "");
        // No ownership or ACL header: new buckets default to `BucketOwnerEnforced` (ACLs off),
        // and sending `x-amz-object-ownership` takes `s3:PutBucketOwnershipControls`, which
        // storage provisioning does not grant and protected management denies.
        let mut builder = self.client.request(Method::PUT, &url).host(&host);

        if let Some(body_xml) = body {
            builder = builder
                .content_type_xml()
                .content_sha256(&body_xml)
                .body(body_xml);
        } else {
            // Even when the body is empty we still set the SHA-256 of an empty string.
            builder = builder.content_sha256("");
        }

        let result =
            crate::aws::aws_request_utils::sign_send_no_response(builder, &self.sign_config())
                .await;

        Self::map_result(result, "CreateBucket", bucket)
    }

    async fn put_bucket_abac_tags(
        &self,
        bucket: &str,
        tags: &HashMap<String, String>,
    ) -> Result<()> {
        let host = self.host(bucket);
        let body = Self::bucket_tagging_xml(tags);
        let digest = md5::compute(body.as_bytes());
        let content_md5 = STANDARD.encode(digest.0);
        let builder = self
            .client
            .request(Method::PUT, self.url(bucket, "?tagging"))
            .host(&host)
            .content_type_xml()
            .header("content-md5", &content_md5)
            .content_sha256(&body)
            .body(body);

        let result =
            crate::aws::aws_request_utils::sign_send_no_response(builder, &self.sign_config())
                .await;

        Self::map_result(result, "PutBucketTagging", bucket)
    }

    async fn get_bucket_tagging(&self, bucket: &str) -> Result<HashMap<String, String>> {
        let url = self.url(bucket, "?tagging");
        let (status, body) = self
            .send_for_text(
                Method::GET,
                &url,
                self.host(bucket),
                "GetBucketTagging",
                bucket,
            )
            .await?;

        // Callers decide from this answer whether a bucket with their name already exists, so
        // a response that cannot be read must never look like "no such bucket".
        let Some(body) = body else {
            return Err(AlienError::new(ErrorData::HttpRequestFailed {
                message: format!(
                    "GetBucketTagging for '{}' returned HTTP {} with an unreadable body",
                    bucket, status
                ),
            }));
        };

        if status.is_success() {
            let tagging: BucketTagging = quick_xml::de::from_str(&body)
                .into_alien_error()
                .context(ErrorData::SerializationError {
                    message: format!(
                        "Failed to parse the GetBucketTagging response for '{}'",
                        bucket
                    ),
                })?;
            return Ok(tagging
                .tag_set
                .tags
                .into_iter()
                .map(|tag| (tag.key, tag.value))
                .collect());
        }

        // S3 answers 404 both for a missing bucket (`NoSuchBucket`) and for an existing bucket
        // with no tags (`NoSuchTagSet`). Only an explicit `NoSuchBucket` means the bucket is
        // gone; a 404 S3 did not explain is an error to retry, not a missing bucket.
        if status == StatusCode::NOT_FOUND {
            let code = quick_xml::de::from_str::<S3ErrorResponse>(&body)
                .ok()
                .map(|error| error.code);
            match code.as_deref() {
                Some("NoSuchTagSet") => return Ok(HashMap::new()),
                Some("NoSuchBucket") => {}
                _ => {
                    return Err(AlienError::new(ErrorData::HttpResponseError {
                        message: format!(
                            "GetBucketTagging for '{}' returned 404 without NoSuchBucket or NoSuchTagSet",
                            bucket
                        ),
                        url,
                        http_status: status.as_u16(),
                        http_request_text: None,
                        http_response_text: Some(body),
                    }));
                }
            }
        }

        Err(Self::response_error(
            status,
            body,
            url,
            "GetBucketTagging",
            bucket,
        ))
    }

    async fn head_bucket(&self, bucket: &str) -> Result<()> {
        let host = self.host(bucket);
        self.request_no_body(
            Method::HEAD,
            self.url(bucket, ""),
            host,
            "HeadBucket",
            bucket,
        )
        .await
    }

    async fn get_bucket_versioning(&self, bucket: &str) -> Result<GetBucketVersioningOutput> {
        let host = self.host(bucket);
        self.request_xml(
            Method::GET,
            self.url(bucket, "?versioning"),
            host,
            String::new(),
            "GetBucketVersioning",
            bucket,
        )
        .await
    }

    async fn get_bucket_lifecycle_configuration(
        &self,
        bucket: &str,
    ) -> Result<LifecycleConfiguration> {
        let operation = "GetBucketLifecycleConfiguration";
        let url = self.url(bucket, "?lifecycle");
        self.credentials.ensure_fresh().await?;
        let response = keep_interceptor_failure_final(
            self.client
                .request(Method::GET, &url)
                .host(&self.host(bucket))
                .content_sha256("")
                .sign_aws_request(&self.sign_config())?
                .with_retry()
                .send_raw()
                .await
                .context(ErrorData::HttpRequestFailed {
                    message: format!("{operation} request failed for '{bucket}'"),
                }),
        )?;
        let status = response.status();
        let minimum_size = response
            .headers()
            .get(TRANSITION_DEFAULT_MINIMUM_OBJECT_SIZE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = if status.is_success() {
            // A configuration that didn't arrive whole must not read as an unreadable one.
            response
                .text()
                .await
                .into_alien_error()
                .context(ErrorData::HttpRequestFailed {
                    message: format!("{operation} response body for '{bucket}' could not be read"),
                })?
        } else {
            response.text().await.unwrap_or_default()
        };
        if !status.is_success() {
            return Err(Self::response_error(status, body, url, operation, bucket));
        }
        let mut configuration: LifecycleConfiguration =
            quick_xml::de::from_str(&body).map_err(|error| {
                AlienError::new(ErrorData::HttpResponseError {
                    message: format!("Invalid XML response to {operation}: {error}"),
                    url: url.clone(),
                    http_status: status.as_u16(),
                    http_request_text: None,
                    http_response_text: Some(body.clone()),
                })
            })?;
        configuration.transition_default_minimum_object_size = minimum_size;
        Ok(configuration)
    }

    async fn get_bucket_encryption(&self, bucket: &str) -> Result<GetBucketEncryptionOutput> {
        let host = self.host(bucket);
        self.request_xml(
            Method::GET,
            self.url(bucket, "?encryption"),
            host,
            String::new(),
            "GetBucketEncryption",
            bucket,
        )
        .await
    }

    async fn get_public_access_block(
        &self,
        bucket: &str,
    ) -> Result<PublicAccessBlockConfiguration> {
        let host = self.host(bucket);
        self.request_xml(
            Method::GET,
            self.url(bucket, "?publicAccessBlock"),
            host,
            String::new(),
            "GetPublicAccessBlock",
            bucket,
        )
        .await
    }

    async fn get_bucket_policy(&self, bucket: &str) -> Result<GetBucketPolicyOutput> {
        let host = self.host(bucket);
        let policy = self
            .request_text(
                Method::GET,
                self.url(bucket, "?policy"),
                host,
                "GetBucketPolicy",
                bucket,
            )
            .await?;
        Ok(GetBucketPolicyOutput { policy })
    }

    async fn get_bucket_acl(&self, bucket: &str) -> Result<GetBucketAclOutput> {
        let host = self.host(bucket);
        self.request_xml(
            Method::GET,
            self.url(bucket, "?acl"),
            host,
            String::new(),
            "GetBucketAcl",
            bucket,
        )
        .await
    }

    async fn set_bucket_cors(
        &self,
        bucket: &str,
        read_origins: &[String],
        upload_origins: &[String],
    ) -> Result<()> {
        self.credentials.ensure_fresh().await?;
        let (method, body, operation) = if read_origins.is_empty() && upload_origins.is_empty() {
            (Method::DELETE, String::new(), "DeleteBucketCors")
        } else {
            let mut body = String::from(
                "<CORSConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
            );
            let push_origins = |body: &mut String, origins: &[String]| {
                for origin in origins {
                    body.push_str("<AllowedOrigin>");
                    body.push_str(&Self::escape_xml(origin));
                    body.push_str("</AllowedOrigin>");
                }
            };
            if !read_origins.is_empty() {
                body.push_str("<CORSRule>");
                push_origins(&mut body, read_origins);
                body.push_str("<AllowedMethod>GET</AllowedMethod><AllowedMethod>HEAD</AllowedMethod><AllowedHeader>*</AllowedHeader><ExposeHeader>ETag</ExposeHeader><ExposeHeader>Content-Range</ExposeHeader><ExposeHeader>Accept-Ranges</ExposeHeader><MaxAgeSeconds>3600</MaxAgeSeconds></CORSRule>");
            }
            if !upload_origins.is_empty() {
                body.push_str("<CORSRule>");
                push_origins(&mut body, upload_origins);
                body.push_str("<AllowedMethod>PUT</AllowedMethod>");
                for header in AWS_SIGNED_UPLOAD_HEADERS {
                    body.push_str(&format!("<AllowedHeader>{header}</AllowedHeader>"));
                }
                for header in SIGNED_UPLOAD_EXPOSED_HEADERS {
                    body.push_str(&format!("<ExposeHeader>{header}</ExposeHeader>"));
                }
                body.push_str("<MaxAgeSeconds>3600</MaxAgeSeconds></CORSRule>");
            }
            body.push_str("</CORSConfiguration>");
            (Method::PUT, body, "PutBucketCors")
        };
        let mut builder = self
            .client
            .request(method.clone(), self.url(bucket, "?cors"))
            .host(&self.host(bucket))
            .content_sha256(&body);
        if method == Method::PUT {
            builder = builder
                .content_type_xml()
                .header(
                    "Content-MD5",
                    STANDARD.encode(md5::compute(body.as_bytes()).as_ref()),
                )
                .body(body);
        }
        let result =
            crate::aws::aws_request_utils::sign_send_no_response_once(builder, &self.sign_config())
                .await;
        Self::map_result(result, operation, bucket)
    }

    async fn put_bucket_versioning(&self, bucket: &str, status: VersioningStatus) -> Result<()> {
        let host = self.host(bucket);
        let config = VersioningConfiguration {
            status: Some(status),
        };
        let body = quick_xml::se::to_string_with_root("VersioningConfiguration", &config)
            .into_alien_error()
            .context(ErrorData::SerializationError {
                message: format!(
                    "Failed to serialize VersioningConfiguration for bucket '{}'",
                    bucket
                ),
            })?;

        let url = self.url(bucket, "?versioning");
        let builder = self
            .client
            .request(Method::PUT, &url)
            .host(&host)
            .content_type_xml()
            .content_sha256(&body)
            .body(body);

        let result =
            crate::aws::aws_request_utils::sign_send_no_response(builder, &self.sign_config())
                .await;

        Self::map_result(result, "PutBucketVersioning", bucket)
    }

    async fn put_bucket_kms_encryption(&self, bucket: &str, kms_key_arn: &str) -> Result<()> {
        let host = self.host(bucket);
        let body = format!(
            "<ServerSideEncryptionConfiguration><Rule><ApplyServerSideEncryptionByDefault>\
             <SSEAlgorithm>aws:kms</SSEAlgorithm><KMSMasterKeyID>{}</KMSMasterKeyID>\
             </ApplyServerSideEncryptionByDefault><BucketKeyEnabled>true</BucketKeyEnabled>\
             </Rule></ServerSideEncryptionConfiguration>",
            xml_escape(kms_key_arn)
        );
        let digest = md5::compute(body.as_bytes());
        let content_md5 = STANDARD.encode(digest.0);
        let builder = self
            .client
            .request(Method::PUT, &self.url(bucket, "?encryption"))
            .host(&host)
            .content_type_xml()
            .header("content-md5", &content_md5)
            .content_sha256(&body)
            .body(body);
        let result =
            crate::aws::aws_request_utils::sign_send_no_response(builder, &self.sign_config())
                .await;
        Self::map_result(result, "PutBucketEncryption", bucket)
    }

    async fn put_public_access_block(
        &self,
        bucket: &str,
        configuration: PublicAccessBlockConfiguration,
    ) -> Result<()> {
        let host = self.host(bucket);
        let body =
            quick_xml::se::to_string_with_root("PublicAccessBlockConfiguration", &configuration)
                .into_alien_error()
                .context(ErrorData::SerializationError {
                    message: format!(
                        "Failed to serialize PublicAccessBlockConfiguration for bucket '{}'",
                        bucket
                    ),
                })?;

        let builder = self
            .client
            .request(Method::PUT, &self.url(bucket, "?publicAccessBlock"))
            .host(&host)
            .content_type_xml()
            .content_sha256(&body)
            .body(body);

        let result =
            crate::aws::aws_request_utils::sign_send_no_response(builder, &self.sign_config())
                .await;

        Self::map_result(result, "PutPublicAccessBlock", bucket)
    }

    async fn put_bucket_policy(&self, bucket: &str, policy: &str) -> Result<()> {
        let host = self.host(bucket);
        let body = policy.to_string();

        let builder = self
            .client
            .request(Method::PUT, &self.url(bucket, "?policy"))
            .host(&host)
            .content_type_json()
            .content_sha256(&body)
            .body(body);

        let result =
            crate::aws::aws_request_utils::sign_send_no_response(builder, &self.sign_config())
                .await;

        Self::map_result(result, "PutBucketPolicy", bucket)
    }

    async fn delete_bucket_policy(&self, bucket: &str) -> Result<()> {
        let host = self.host(bucket);
        self.request_no_body(
            Method::DELETE,
            self.url(bucket, "?policy"),
            host,
            "DeleteBucketPolicy",
            bucket,
        )
        .await
    }

    async fn put_bucket_lifecycle_configuration(
        &self,
        bucket: &str,
        configuration: &LifecycleConfiguration,
    ) -> Result<()> {
        let host = self.host(bucket);
        let body = quick_xml::se::to_string_with_root("LifecycleConfiguration", configuration)
            .into_alien_error()
            .context(ErrorData::SerializationError {
                message: format!(
                    "Failed to serialize LifecycleConfiguration for bucket '{}'",
                    bucket
                ),
            })?;

        // Compute Content-MD5 header as required by S3 for some configuration APIs
        let digest = md5::compute(body.as_bytes());
        let content_md5 = STANDARD.encode(digest.0);

        let builder = self
            .client
            .request(Method::PUT, &self.url(bucket, "?lifecycle"))
            .host(&host)
            .content_type_xml()
            .header("content-md5", &content_md5)
            .content_sha256(&body)
            .body(body);
        // Without the header S3 resets the setting to its default.
        let builder = match &configuration.transition_default_minimum_object_size {
            Some(size) => builder.header(TRANSITION_DEFAULT_MINIMUM_OBJECT_SIZE, size),
            None => builder,
        };

        let result =
            crate::aws::aws_request_utils::sign_send_no_response(builder, &self.sign_config())
                .await;

        Self::map_result(result, "PutBucketLifecycleConfiguration", bucket)
    }

    async fn delete_bucket_lifecycle(&self, bucket: &str) -> Result<()> {
        let host = self.host(bucket);
        self.request_no_body(
            Method::DELETE,
            self.url(bucket, "?lifecycle"),
            host,
            "DeleteBucketLifecycle",
            bucket,
        )
        .await
    }

    async fn list_objects_v2(
        &self,
        bucket: &str,
        prefix: Option<String>,
        continuation_token: Option<String>,
    ) -> Result<ListObjectsV2Output> {
        let host = self.host(bucket);
        let mut url = self.url(bucket, "?list-type=2");
        if let Some(p) = prefix {
            url.push_str(&format!(
                "&prefix={}",
                form_urlencoded::byte_serialize(p.as_bytes()).collect::<String>()
            ));
        }
        if let Some(ct) = continuation_token {
            url.push_str(&format!(
                "&continuation-token={}",
                form_urlencoded::byte_serialize(ct.as_bytes()).collect::<String>()
            ));
        }
        self.request_xml(
            Method::GET,
            url,
            host,
            String::new(),
            "ListObjectsV2",
            bucket,
        )
        .await
    }

    async fn delete_objects(
        &self,
        bucket: &str,
        objects: &[ObjectIdentifier],
        quiet: bool,
    ) -> Result<DeleteObjectsOutput> {
        let host = self.host(bucket);
        let delete_request = DeleteObjectsRequest {
            object: objects.to_vec(),
            quiet: Some(quiet),
        };
        let body = quick_xml::se::to_string_with_root("Delete", &delete_request)
            .into_alien_error()
            .context(ErrorData::SerializationError {
                message: format!("Failed to serialize Delete request for bucket '{}'", bucket),
            })?;
        let digest = md5::compute(body.as_bytes());
        let content_md5 = STANDARD.encode(digest.0);
        let result = self
            .client
            .post(&self.url(bucket, "?delete"))
            .host(&host)
            .content_type_xml()
            .header("content-md5", &content_md5)
            .content_sha256(&body)
            .body(body)
            .sign_aws_request(&self.sign_config())?
            .with_retry()
            .send_xml::<DeleteObjectsOutput>()
            .await;
        Self::map_result(result, "DeleteObjects", bucket)
    }

    async fn empty_bucket(&self, bucket: &str) -> Result<()> {
        // ------------------------------------------------------------------
        // 1. Try to delete *all* versions + delete-markers (if bucket is versioned)
        // ------------------------------------------------------------------
        let mut key_marker: Option<String> = None;
        let mut version_id_marker: Option<String> = None;

        loop {
            // Attempt to list object versions using the current pagination markers
            let versions_res = self
                .list_object_versions(bucket, key_marker.clone(), version_id_marker.clone())
                .await;

            match versions_res {
                Ok(versions) => {
                    // Collect all versions & delete-markers that were returned in this page
                    let mut objects: Vec<ObjectIdentifier> =
                        Vec::with_capacity(versions.version.len() + versions.delete_marker.len());
                    for v in &versions.version {
                        objects.push(ObjectIdentifier {
                            key: v.key.clone(),
                            version_id: Some(v.version_id.clone()),
                        });
                    }
                    for m in &versions.delete_marker {
                        objects.push(ObjectIdentifier {
                            key: m.key.clone(),
                            version_id: Some(m.version_id.clone()),
                        });
                    }

                    // Delete the collected objects (S3 allows up to 1000 identifiers per call;
                    // the list API is already limited to 1000, so this is safe)
                    if !objects.is_empty() {
                        self.delete_objects(bucket, &objects, true).await?;
                    }

                    // Continue if another page is available
                    if versions.is_truncated {
                        key_marker = versions.next_key_marker.clone();
                        version_id_marker = versions.next_version_id_marker.clone();
                        continue;
                    }

                    // All versions deleted
                    break;
                }
                Err(e) => {
                    // If the bucket is *not* versioned, AWS S3 will respond with a 400
                    // InvalidArgument error. When that happens, fall back to the
                    // non-versioned deletion path below.
                    // A parsed S3 error arrives as `RemoteRequestRejected`; a body that isn't
                    // S3 error XML stays the raw `HttpResponseError`.
                    if matches!(
                        e.error,
                        Some(ErrorData::RemoteRequestRejected {
                            http_status: 400,
                            ..
                        }) | Some(ErrorData::HttpResponseError {
                            http_status: 400,
                            ..
                        })
                    ) {
                        // Non-versioned bucket – break out of the versions loop
                        break;
                    }

                    // If the bucket itself does not exist – treat as already empty.
                    if matches!(e.error, Some(ErrorData::RemoteResourceNotFound { .. })) {
                        return Ok(());
                    }

                    // Otherwise bubble up the error.
                    return Err(e);
                }
            }
        }

        // ------------------------------------------------------------------
        // 2. Delete *current* objects for non-versioned buckets (or any leftovers)
        // ------------------------------------------------------------------
        let mut continuation_token: Option<String> = None;
        loop {
            let list_res = match self
                .list_objects_v2(bucket, None, continuation_token.clone())
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    // Treat missing bucket as success for idempotency
                    if matches!(e.error, Some(ErrorData::RemoteResourceNotFound { .. })) {
                        return Ok(());
                    }
                    return Err(e);
                }
            };

            // Convert the listing to ObjectIdentifier list (no version IDs)
            let objects: Vec<ObjectIdentifier> = list_res
                .contents
                .iter()
                .map(|obj| ObjectIdentifier {
                    key: obj.key.clone(),
                    version_id: None,
                })
                .collect();

            if !objects.is_empty() {
                self.delete_objects(bucket, &objects, true).await?;
            }

            if list_res.is_truncated {
                continuation_token = list_res.next_continuation_token.clone();
            } else {
                break;
            }
        }

        Ok(())
    }

    async fn list_object_versions(
        &self,
        bucket: &str,
        key_marker: Option<String>,
        version_id_marker: Option<String>,
    ) -> Result<ListVersionsOutput> {
        let host = self.host(bucket);
        let mut url = self.url(bucket, "?versions");
        if let Some(k) = key_marker {
            url.push_str(&format!(
                "&key-marker={}",
                form_urlencoded::byte_serialize(k.as_bytes()).collect::<String>()
            ));
        }
        if let Some(v) = version_id_marker {
            url.push_str(&format!(
                "&version-id-marker={}",
                form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()
            ));
        }
        url.push_str("&max-keys=1000");
        self.request_xml(
            Method::GET,
            url,
            host,
            String::new(),
            "ListObjectVersions",
            bucket,
        )
        .await
    }

    async fn delete_bucket(&self, bucket: &str) -> Result<()> {
        let host = self.host(bucket);
        self.request_no_body(
            Method::DELETE,
            self.url(bucket, ""),
            host,
            "DeleteBucket",
            bucket,
        )
        .await
    }

    async fn get_bucket_location(&self, bucket: &str) -> Result<GetBucketLocationOutput> {
        let host = self.host(bucket);
        self.request_xml(
            Method::GET,
            self.url(bucket, "?location"),
            host,
            String::new(),
            "GetBucketLocation",
            bucket,
        )
        .await
    }

    async fn put_object(&self, request: &PutObjectRequest) -> Result<PutObjectOutput> {
        let host = self.host(&request.bucket);
        let encoded_key = Self::encode_key(&request.key);
        let url = self.url(&request.bucket, &format!("/{}", encoded_key));

        debug!(
            bucket = %request.bucket,
            key = %request.key,
            url = %url,
            host = %host,
            body_len = request.body.len(),
            "S3 PutObject request"
        );

        let mut builder = self
            .client
            .request(Method::PUT, &url)
            .host(&host)
            .content_sha256_bytes(&request.body);

        // Set Content-Type
        if let Some(ref content_type) = request.content_type {
            builder = builder.header("content-type", content_type);
        } else {
            builder = builder.header("content-type", "application/octet-stream");
        }

        // Set Content-MD5 if provided, otherwise calculate it
        let content_md5 = if let Some(ref md5) = request.content_md5 {
            md5.clone()
        } else {
            let digest = md5::compute(&request.body);
            STANDARD.encode(digest.0)
        };
        builder = builder.header("content-md5", content_md5);

        // Set optional headers
        if let Some(ref sse) = request.server_side_encryption {
            builder = builder.header("x-amz-server-side-encryption", sse);
        }
        if let Some(ref storage_class) = request.storage_class {
            builder = builder.header("x-amz-storage-class", storage_class);
        }

        builder = builder.body(request.body.clone());

        // Sign the request
        let signed_builder = builder.sign_aws_request(&self.object_sign_config())?;

        // Execute the request with retry
        let response =
            signed_builder
                .with_retry()
                .send_raw()
                .await
                .context(ErrorData::HttpRequestFailed {
                    message: format!(
                        "PutObject request failed for {}/{}",
                        request.bucket, request.key
                    ),
                })?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();

            if let Some(mapped) = Self::map_s3_error(status, &body, "PutObject", &request.key) {
                return Err(AlienError::new(ErrorData::HttpResponseError {
                    message: format!("PutObject failed: {}", body),
                    url: url.clone(),
                    http_status: status.as_u16(),
                    http_request_text: None,
                    http_response_text: Some(body.clone()),
                })
                .context(mapped));
            } else {
                return Err(AlienError::new(ErrorData::HttpResponseError {
                    message: format!("PutObject failed with status: {}", status),
                    url: url,
                    http_status: status.as_u16(),
                    http_request_text: None,
                    http_response_text: Some(body),
                }));
            }
        }

        let headers = response.headers();

        Ok(PutObjectOutput {
            e_tag: headers
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            version_id: headers
                .get("x-amz-version-id")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            server_side_encryption: headers
                .get("x-amz-server-side-encryption")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
        })
    }

    async fn get_object(&self, request: &GetObjectRequest) -> Result<GetObjectOutput> {
        let host = self.host(&request.bucket);
        let encoded_key = Self::encode_key(&request.key);
        let mut url = self.url(&request.bucket, &format!("/{}", encoded_key));

        if let Some(ref version_id) = request.version_id {
            url.push_str(&format!(
                "?versionId={}",
                form_urlencoded::byte_serialize(version_id.as_bytes()).collect::<String>()
            ));
        }

        debug!(
            bucket = %request.bucket,
            key = %request.key,
            url = %url,
            host = %host,
            "S3 GetObject request"
        );

        let mut builder = self
            .client
            .request(Method::GET, &url)
            .host(&host)
            .content_sha256("");

        // Set Range header if provided
        if let Some(ref range) = request.range {
            builder = builder.header("range", range);
        }

        // Sign the request
        let signed_builder = builder.sign_aws_request(&self.object_sign_config())?;

        // Execute the request with retry
        let response =
            signed_builder
                .with_retry()
                .send_raw()
                .await
                .context(ErrorData::HttpRequestFailed {
                    message: format!(
                        "GetObject request failed for {}/{}",
                        request.bucket, request.key
                    ),
                })?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();

            if let Some(mapped) = Self::map_s3_error(status, &body, "GetObject", &request.key) {
                return Err(AlienError::new(ErrorData::HttpResponseError {
                    message: format!("GetObject failed: {}", body),
                    url: url.clone(),
                    http_status: status.as_u16(),
                    http_request_text: None,
                    http_response_text: Some(body.clone()),
                })
                .context(mapped));
            } else {
                return Err(AlienError::new(ErrorData::HttpResponseError {
                    message: format!("GetObject failed with status: {}", status),
                    url: url,
                    http_status: status.as_u16(),
                    http_request_text: None,
                    http_response_text: Some(body),
                }));
            }
        }

        // Clone header values before consuming the response
        let content_length = response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<i64>().ok());
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let e_tag = response
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let last_modified = response
            .headers()
            .get("last-modified")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let version_id = response
            .headers()
            .get("x-amz-version-id")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let server_side_encryption = response
            .headers()
            .get("x-amz-server-side-encryption")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let storage_class = response
            .headers()
            .get("x-amz-storage-class")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        let body = response
            .bytes()
            .await
            .into_alien_error()
            .context(ErrorData::HttpRequestFailed {
                message: format!(
                    "Failed to read GetObject response body for {}/{}",
                    request.bucket, request.key
                ),
            })?
            .to_vec();

        Ok(GetObjectOutput {
            body,
            content_type,
            content_length,
            e_tag,
            last_modified,
            version_id,
            server_side_encryption,
            storage_class,
        })
    }

    async fn head_object(&self, request: &HeadObjectRequest) -> Result<HeadObjectOutput> {
        let host = self.host(&request.bucket);
        let encoded_key = Self::encode_key(&request.key);
        let mut url = self.url(&request.bucket, &format!("/{}", encoded_key));

        if let Some(ref version_id) = request.version_id {
            url.push_str(&format!(
                "?versionId={}",
                form_urlencoded::byte_serialize(version_id.as_bytes()).collect::<String>()
            ));
        }

        debug!(
            bucket = %request.bucket,
            key = %request.key,
            url = %url,
            host = %host,
            "S3 HeadObject request"
        );

        let builder = self
            .client
            .request(Method::HEAD, &url)
            .host(&host)
            .content_sha256("");

        // Sign the request
        let signed_builder = builder.sign_aws_request(&self.object_sign_config())?;

        // Execute the request with retry
        let response =
            signed_builder
                .with_retry()
                .send_raw()
                .await
                .context(ErrorData::HttpRequestFailed {
                    message: format!(
                        "HeadObject request failed for {}/{}",
                        request.bucket, request.key
                    ),
                })?;

        if !response.status().is_success() {
            let status = response.status();
            // HEAD responses don't have a body, so we can't parse S3 error XML

            if let Some(mapped) = Self::map_s3_error(status, "", "HeadObject", &request.key) {
                return Err(AlienError::new(ErrorData::HttpResponseError {
                    message: format!("HeadObject failed with status: {}", status),
                    url: url.clone(),
                    http_status: status.as_u16(),
                    http_request_text: None,
                    http_response_text: None,
                })
                .context(mapped));
            } else {
                return Err(AlienError::new(ErrorData::HttpResponseError {
                    message: format!("HeadObject failed with status: {}", status),
                    url: url,
                    http_status: status.as_u16(),
                    http_request_text: None,
                    http_response_text: None,
                }));
            }
        }

        let headers = response.headers();
        let content_length = headers
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<i64>().ok());
        let delete_marker = headers
            .get("x-amz-delete-marker")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<bool>().ok());

        Ok(HeadObjectOutput {
            content_type: headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            content_length,
            e_tag: headers
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            last_modified: headers
                .get("last-modified")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            version_id: headers
                .get("x-amz-version-id")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            server_side_encryption: headers
                .get("x-amz-server-side-encryption")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            storage_class: headers
                .get("x-amz-storage-class")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            delete_marker,
        })
    }

    async fn put_bucket_notification_configuration(
        &self,
        bucket: &str,
        configuration: &NotificationConfiguration,
    ) -> Result<()> {
        let host = self.host(bucket);
        let body = quick_xml::se::to_string_with_root("NotificationConfiguration", configuration)
            .into_alien_error()
            .context(ErrorData::SerializationError {
                message: format!(
                    "Failed to serialize NotificationConfiguration for bucket '{}'",
                    bucket
                ),
            })?;

        let builder = self
            .client
            .request(Method::PUT, &self.url(bucket, "?notification"))
            .host(&host)
            .content_type_xml()
            .content_sha256(&body)
            .body(body);

        let result =
            crate::aws::aws_request_utils::sign_send_no_response(builder, &self.sign_config())
                .await;

        Self::map_result(result, "PutBucketNotificationConfiguration", bucket)
    }

    async fn get_bucket_notification_configuration(
        &self,
        bucket: &str,
    ) -> Result<NotificationConfiguration> {
        let host = self.host(bucket);
        self.request_xml(
            Method::GET,
            self.url(bucket, "?notification"),
            host,
            String::new(),
            "GetBucketNotificationConfiguration",
            bucket,
        )
        .await
    }
}

// -------------------------------------------------------------------------
// Error struct
// -------------------------------------------------------------------------
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct S3ErrorResponse {
    pub code: String,
    pub message: String,
}

/// `GetBucketTagging` response body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct BucketTagging {
    #[serde(default)]
    tag_set: BucketTagSet,
}

#[derive(Debug, Default, Deserialize)]
struct BucketTagSet {
    #[serde(rename = "Tag", default)]
    tags: Vec<BucketTag>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct BucketTag {
    key: String,
    value: String,
}

// -------------------------------------------------------------------------
// Public data types copied from legacy implementation (unchanged)
// -------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum VersioningStatus {
    Enabled,
    Suspended,
}

#[derive(Debug, Serialize, Builder)]
#[serde(rename_all = "PascalCase")]
struct VersioningConfiguration {
    #[serde(rename = "Status")]
    status: Option<VersioningStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default, Builder)]
#[serde(rename_all = "PascalCase")]
pub struct PublicAccessBlockConfiguration {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_public_acls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignore_public_acls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_public_policy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restrict_public_buckets: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct LifecycleConfiguration {
    /// The namespace S3 sends on the root element, accepted so that any other unknown element
    /// fails to parse instead of being lost on the way back.
    #[serde(rename = "@xmlns", default, skip_serializing)]
    #[builder(default)]
    pub xmlns: XmlNamespace,
    #[serde(rename = "Rule", default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<LifecycleRule>,
    /// The bucket's `x-amz-transition-default-minimum-object-size` setting. S3 sends it as a
    /// header next to the rules, not in them, and resets it on a write that leaves it out.
    #[serde(skip)]
    pub transition_default_minimum_object_size: Option<String>,
}

/// An XML namespace attribute, read and dropped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XmlNamespace;

impl<'de> Deserialize<'de> for XmlNamespace {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        serde::de::IgnoredAny::deserialize(deserializer).map(|_| XmlNamespace)
    }
}

const TRANSITION_DEFAULT_MINIMUM_OBJECT_SIZE: &str = "x-amz-transition-default-minimum-object-size";

/// One S3 lifecycle rule, with every element S3 documents for it. A rule that a caller reads
/// and writes back keeps all of them, and a rule with an element this model doesn't know fails
/// to parse instead of losing that element on the way back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct LifecycleRule {
    #[serde(rename = "ID", skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub status: LifecycleRuleStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<LifecycleRuleFilter>,
    /// The rule's prefix in the format before `Filter`; S3 still returns it for such rules.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiration: Option<LifecycleExpiration>,
    #[serde(rename = "Transition", default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub transitions: Vec<LifecycleTransition>,
    #[serde(
        rename = "NoncurrentVersionTransition",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    #[builder(default)]
    pub noncurrent_version_transitions: Vec<NoncurrentVersionTransition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub noncurrent_version_expiration: Option<NoncurrentVersionExpiration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abort_incomplete_multipart_upload: Option<AbortIncompleteMultipartUpload>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum LifecycleRuleStatus {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct LifecycleRuleFilter {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<LifecycleTag>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_size_greater_than: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_size_less_than: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub and: Option<LifecycleRuleAndOperator>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct LifecycleRuleAndOperator {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(rename = "Tag", default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<LifecycleTag>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_size_greater_than: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_size_less_than: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct LifecycleTag {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct LifecycleExpiration {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expired_object_delete_marker: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct LifecycleTransition {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_class: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct NoncurrentVersionTransition {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub noncurrent_days: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newer_noncurrent_versions: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_class: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct NoncurrentVersionExpiration {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub noncurrent_days: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newer_noncurrent_versions: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Builder)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct AbortIncompleteMultipartUpload {
    pub days_after_initiation: i32,
}

#[derive(Debug, Serialize, Builder)]
#[serde(rename_all = "PascalCase")]
pub struct DeleteObjectsRequest {
    #[serde(rename = "Object")]
    object: Vec<ObjectIdentifier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quiet: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Builder)]
#[serde(rename_all = "PascalCase")]
pub struct ObjectIdentifier {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DeleteObjectsOutput {
    #[serde(rename = "Deleted", default, skip_serializing_if = "Vec::is_empty")]
    pub deleted: Vec<DeletedObject>,
    #[serde(rename = "Error", default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<ErrorObject>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DeletedObject {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ErrorObject {
    pub key: String,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ListObjectsV2Output {
    #[serde(default)]
    pub contents: Vec<Object>,
    pub name: String,
    pub max_keys: i32,
    pub key_count: i32,
    pub is_truncated: bool,
    pub next_continuation_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Object {
    pub key: String,
    pub last_modified: String,
    pub e_tag: String,
    pub size: i64,
    pub storage_class: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ListVersionsOutput {
    #[serde(default, rename = "Version")]
    pub version: Vec<ObjectVersion>,
    #[serde(default, rename = "DeleteMarker")]
    pub delete_marker: Vec<DeleteMarker>,
    pub is_truncated: bool,
    pub next_key_marker: Option<String>,
    pub next_version_id_marker: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ObjectVersion {
    pub key: String,
    pub version_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DeleteMarker {
    pub key: String,
    pub version_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct GetBucketLocationOutput {
    #[serde(rename = "$text", default)]
    pub location_constraint: Option<String>,
}

impl GetBucketLocationOutput {
    /// Resolve region from the LocationConstraint element. For "", treat as us-east-1.
    pub fn region(&self) -> String {
        match &self.location_constraint {
            None => "us-east-1".to_string(),
            Some(s) if s.is_empty() => "us-east-1".to_string(),
            Some(s) => s.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct GetBucketVersioningOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<VersioningStatus>,
    #[serde(rename = "MfaDelete", skip_serializing_if = "Option::is_none")]
    pub mfa_delete: Option<MfaDeleteStatus>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum MfaDeleteStatus {
    Enabled,
    Disabled,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct GetBucketEncryptionOutput {
    #[serde(rename = "Rule", default)]
    pub rules: Vec<ServerSideEncryptionRule>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ServerSideEncryptionRule {
    pub apply_server_side_encryption_by_default: Option<ServerSideEncryptionByDefault>,
    pub bucket_key_enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ServerSideEncryptionByDefault {
    #[serde(rename = "SSEAlgorithm")]
    pub sse_algorithm: Option<String>,
    #[serde(rename = "KMSMasterKeyID")]
    pub kms_master_key_id: Option<String>,
}

#[derive(Debug)]
pub struct GetBucketPolicyOutput {
    pub policy: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct GetBucketAclOutput {
    pub owner: Option<BucketOwner>,
    #[serde(default)]
    pub access_control_list: AccessControlList,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct BucketOwner {
    pub id: Option<String>,
    pub display_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct AccessControlList {
    #[serde(rename = "Grant", default)]
    pub grants: Vec<AclGrant>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct AclGrant {
    pub permission: Option<String>,
}

// -------------------------------------------------------------------------
// Object operations: PutObject, GetObject, HeadObject
// -------------------------------------------------------------------------

/// Request parameters for PutObject operation
#[derive(Debug, Builder)]
pub struct PutObjectRequest {
    /// Bucket name
    pub bucket: String,
    /// Object key
    pub key: String,
    /// Object data
    pub body: Vec<u8>,
    /// Content-Type header value
    pub content_type: Option<String>,
    /// Content-MD5 header value (base64-encoded MD5 digest)
    pub content_md5: Option<String>,
    /// Server-side encryption algorithm (e.g., "AES256")
    pub server_side_encryption: Option<String>,
    /// Storage class (e.g., "STANDARD", "GLACIER")
    pub storage_class: Option<String>,
}

/// Response from PutObject operation
#[derive(Debug)]
pub struct PutObjectOutput {
    /// Entity tag for the uploaded object
    pub e_tag: Option<String>,
    /// Version ID if versioning is enabled
    pub version_id: Option<String>,
    /// Server-side encryption algorithm used
    pub server_side_encryption: Option<String>,
}

/// Request parameters for GetObject operation
#[derive(Debug, Builder)]
pub struct GetObjectRequest {
    /// Bucket name
    pub bucket: String,
    /// Object key
    pub key: String,
    /// Version ID if requesting a specific version
    pub version_id: Option<String>,
    /// Byte range to retrieve (e.g., "bytes=0-1023")
    pub range: Option<String>,
}

/// Response from GetObject operation
#[derive(Debug)]
pub struct GetObjectOutput {
    /// Object data
    pub body: Vec<u8>,
    /// Content-Type of the object
    pub content_type: Option<String>,
    /// Content-Length of the object
    pub content_length: Option<i64>,
    /// Entity tag
    pub e_tag: Option<String>,
    /// Last modified timestamp
    pub last_modified: Option<String>,
    /// Version ID if versioning is enabled
    pub version_id: Option<String>,
    /// Server-side encryption algorithm used
    pub server_side_encryption: Option<String>,
    /// Storage class
    pub storage_class: Option<String>,
}

/// Request parameters for HeadObject operation
#[derive(Debug, Builder)]
pub struct HeadObjectRequest {
    /// Bucket name
    pub bucket: String,
    /// Object key
    pub key: String,
    /// Version ID if requesting a specific version
    pub version_id: Option<String>,
}

/// Response from HeadObject operation
#[derive(Debug)]
pub struct HeadObjectOutput {
    /// Content-Type of the object
    pub content_type: Option<String>,
    /// Content-Length of the object
    pub content_length: Option<i64>,
    /// Entity tag
    pub e_tag: Option<String>,
    /// Last modified timestamp
    pub last_modified: Option<String>,
    /// Version ID if versioning is enabled
    pub version_id: Option<String>,
    /// Server-side encryption algorithm used
    pub server_side_encryption: Option<String>,
    /// Storage class
    pub storage_class: Option<String>,
    /// Whether the object is a delete marker
    pub delete_marker: Option<bool>,
}

// -------------------------------------------------------------------------
// S3 Bucket Notification Configuration types
// -------------------------------------------------------------------------

/// S3 bucket notification configuration for event-driven triggers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NotificationConfiguration {
    /// Lambda function configurations for S3 event notifications
    #[serde(default, rename = "CloudFunctionConfiguration")]
    pub lambda_function_configurations: Vec<LambdaFunctionConfiguration>,
    /// SQS destinations, including configurations owned by other tools.
    #[serde(default, rename = "QueueConfiguration")]
    pub queue_configurations: Vec<QueueConfiguration>,
    /// SNS destinations, including configurations owned by other tools.
    #[serde(default, rename = "TopicConfiguration")]
    pub topic_configurations: Vec<TopicConfiguration>,
    /// Presence enables EventBridge; absence leaves it disabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_bridge_configuration: Option<EventBridgeConfiguration>,
}

/// Enables S3 event delivery to EventBridge when present in the document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct EventBridgeConfiguration {}

/// An SQS destination and its event/key filters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct QueueConfiguration {
    /// Optional configuration identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Destination queue ARN.
    #[serde(rename = "Queue")]
    pub queue_arn: String,
    /// S3 event names.
    #[serde(rename = "Event")]
    pub events: Vec<String>,
    /// Optional literal prefix/suffix filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<NotificationFilter>,
}

impl QueueConfiguration {
    /// The queue configuration a storage notification rule becomes: object creation events,
    /// filtered by the rule's literal prefix and suffix. Setup, the controller and the verifier
    /// all derive it here.
    pub fn for_rule(
        notification: &alien_core::StorageNotification,
        queue_arn: String,
        id: Option<String>,
    ) -> Self {
        let filter_rules: Vec<FilterRule> = [
            ("prefix", &notification.prefix),
            ("suffix", &notification.suffix),
        ]
        .into_iter()
        .filter_map(|(name, value)| {
            value.as_ref().map(|value| FilterRule {
                name: name.into(),
                value: value.clone(),
            })
        })
        .collect();
        Self {
            id,
            queue_arn,
            events: vec!["s3:ObjectCreated:*".into()],
            filter: (!filter_rules.is_empty()).then(|| NotificationFilter {
                key: S3KeyFilter { filter_rules },
            }),
        }
    }
}

/// An SNS destination and its event/key filters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct TopicConfiguration {
    /// Optional configuration identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Destination topic ARN.
    #[serde(rename = "Topic")]
    pub topic_arn: String,
    /// S3 event names.
    #[serde(rename = "Event")]
    pub events: Vec<String>,
    /// Optional literal prefix/suffix filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<NotificationFilter>,
}

/// Configuration for invoking a Lambda function on S3 events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct LambdaFunctionConfiguration {
    /// Optional identifier for this configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// ARN of the Lambda function to invoke
    #[serde(rename = "CloudFunction")]
    pub lambda_function_arn: String,
    /// S3 event types to trigger on (e.g., "s3:ObjectCreated:*")
    #[serde(rename = "Event")]
    pub events: Vec<String>,
    /// Optional filter rules for object key prefix/suffix
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<NotificationFilter>,
}

/// Filter for S3 notification events based on object key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NotificationFilter {
    /// Key filter with prefix/suffix rules
    #[serde(rename = "S3Key")]
    pub key: S3KeyFilter,
}

/// S3 key-based notification filter rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct S3KeyFilter {
    /// Filter rules (prefix, suffix)
    #[serde(rename = "FilterRule")]
    pub filter_rules: Vec<FilterRule>,
}

/// A single filter rule for S3 key matching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct FilterRule {
    /// Filter name: "prefix" or "suffix"
    pub name: String,
    /// Filter value
    pub value: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::{AwsClientConfig, AwsCredentials, AwsServiceOverrides};
    use httpmock::{
        Method::{GET, PUT},
        MockServer,
    };

    /// The body S3 returns when a lifecycle rule expires objects after 0 days.
    const INVALID_LIFECYCLE_RESPONSE: &str = "<Error><Code>InvalidArgument</Code><Message>'Days' for Expiration action must be a positive integer</Message><ArgumentName>Days</ArgumentName><ArgumentValue>0</ArgumentValue><RequestId>W18WKWW5VRW8J6NJ</RequestId><HostId>26je0Ya8JRBFH47AeqfSept7BLgPa</HostId></Error>";

    fn client(server: &MockServer) -> S3Client {
        let credentials = AwsCredentialProvider::from_config_sync(AwsClientConfig {
            account_id: "123456789012".into(),
            region: "eu-west-1".into(),
            credentials: AwsCredentials::AccessKeys {
                access_key_id: "test-access".into(),
                secret_access_key: "test-secret".into(),
                session_token: None,
            },
            service_overrides: Some(AwsServiceOverrides {
                endpoints: HashMap::from([("s3".into(), server.base_url())]),
            }),
        });
        S3Client::new(Client::new(), credentials)
    }

    /// CreateBucket sends no ownership or ACL header: those need grants storage does not have.
    #[tokio::test]
    async fn a_bucket_is_created_without_ownership_or_acl_headers() {
        let server = MockServer::start_async().await;
        let created = server
            .mock_async(|when, then| {
                when.method(PUT).path("/new-bucket").matches(|req| {
                    !req.headers.iter().flatten().any(|(name, _)| {
                        let name = name.to_ascii_lowercase();
                        name == "x-amz-object-ownership"
                            || name.starts_with("x-amz-grant")
                            || name == "x-amz-acl"
                    })
                });
                then.status(200);
            })
            .await;
        client(&server)
            .create_bucket("new-bucket")
            .await
            .expect("the bucket is created");
        created.assert_async().await;
    }

    fn zero_day_expiration() -> LifecycleConfiguration {
        LifecycleConfiguration::builder()
            .rules(vec![LifecycleRule::builder()
                .id("Rule1".to_string())
                .status(LifecycleRuleStatus::Enabled)
                .filter(LifecycleRuleFilter::builder().build())
                .expiration(LifecycleExpiration::builder().days(0).build())
                .build()])
            .build()
    }

    /// GetBucketLifecycleConfiguration as S3 answered it for a bucket whose rules use every
    /// kind of filter and action (recorded in a test account).
    const RECORDED_LIFECYCLE: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<LifecycleConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Rule><ID>customer-archive</ID><Filter><And><Prefix>archive/</Prefix><Tag><Key>class</Key><Value>cold</Value></Tag><ObjectSizeGreaterThan>1024</ObjectSizeGreaterThan></And></Filter><Status>Enabled</Status><Transition><Days>30</Days><StorageClass>STANDARD_IA</StorageClass></Transition><Transition><Days>90</Days><StorageClass>GLACIER</StorageClass></Transition><Expiration><Days>3650</Days></Expiration><NoncurrentVersionTransition><NoncurrentDays>30</NoncurrentDays><NewerNoncurrentVersions>2</NewerNoncurrentVersions><StorageClass>STANDARD_IA</StorageClass></NoncurrentVersionTransition><NoncurrentVersionExpiration><NoncurrentDays>120</NoncurrentDays><NewerNoncurrentVersions>3</NewerNoncurrentVersions></NoncurrentVersionExpiration></Rule><Rule><ID>customer-tmp</ID><Filter><Tag><Key>tmp</Key><Value>yes</Value></Tag></Filter><Status>Disabled</Status><Expiration><Date>2030-01-01T00:00:00.000Z</Date></Expiration></Rule><Rule><ID>customer-size</ID><Filter><ObjectSizeLessThan>100</ObjectSizeLessThan></Filter><Status>Enabled</Status><Expiration><Days>400</Days></Expiration></Rule><Rule><ID>customer-markers</ID><Filter><Prefix>logs/</Prefix></Filter><Status>Enabled</Status><Expiration><ExpiredObjectDeleteMarker>true</ExpiredObjectDeleteMarker></Expiration><AbortIncompleteMultipartUpload><DaysAfterInitiation>3</DaysAfterInitiation></AbortIncompleteMultipartUpload></Rule></LifecycleConfiguration>";

    /// S3's answer for a bucket without a lifecycle configuration (recorded).
    const NO_LIFECYCLE_RESPONSE: &str = "<Error><Code>NoSuchLifecycleConfiguration</Code><Message>The lifecycle configuration does not exist</Message><BucketName>bucket-st</BucketName><RequestId>HBKF8M33FS72S4S4</RequestId><HostId>OSaiuNVtWqVXei5jXpbQQ/EJ+MBxGeXnEJ1CDbVfNAV95wWWkGCnAveax+WGKiCe9QdxM/gOqgI=</HostId></Error>";

    /// Every element path and text in an XML document, so two documents compare equal when
    /// they hold the same elements, whatever order siblings with different names come in.
    fn xml_leaves(xml: &str) -> Vec<String> {
        use quick_xml::events::Event;
        let mut reader = quick_xml::Reader::from_str(xml);
        reader.config_mut().trim_text(true);
        let mut path: Vec<String> = Vec::new();
        let mut seen: Vec<HashMap<String, usize>> = vec![HashMap::new()];
        let mut leaves = Vec::new();
        loop {
            match reader.read_event().unwrap() {
                Event::Start(element) => {
                    let name = String::from_utf8(element.name().as_ref().to_vec()).unwrap();
                    let index = seen.last_mut().unwrap().entry(name.clone()).or_default();
                    path.push(format!("{name}[{index}]"));
                    *index += 1;
                    seen.push(HashMap::new());
                }
                Event::Text(text) => {
                    leaves.push(format!("{}={}", path.join("/"), text.decode().unwrap()))
                }
                Event::End(_) => {
                    path.pop();
                    seen.pop();
                }
                Event::Eof => break,
                _ => {}
            }
        }
        leaves.sort();
        leaves
    }

    /// A configuration read from S3 and written back holds every element S3 returned, and
    /// keeps the bucket's minimum transition size, which S3 sends as a header.
    #[tokio::test]
    async fn a_lifecycle_configuration_read_from_s3_is_written_back_whole() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/bucket-st")
                    .query_param_exists("lifecycle");
                then.status(200)
                    .header("content-type", "application/xml")
                    .header(
                        "x-amz-transition-default-minimum-object-size",
                        "varies_by_storage_class",
                    )
                    .body(RECORDED_LIFECYCLE);
            })
            .await;
        let written = server
            .mock_async(|when, then| {
                when.method(PUT)
                    .path("/bucket-st")
                    .query_param_exists("lifecycle")
                    .header(
                        "x-amz-transition-default-minimum-object-size",
                        "varies_by_storage_class",
                    );
                then.status(200);
            })
            .await;
        let client = client(&server);

        let configuration = client
            .get_bucket_lifecycle_configuration("bucket-st")
            .await
            .unwrap();
        assert_eq!(configuration.rules.len(), 4);
        client
            .put_bucket_lifecycle_configuration("bucket-st", &configuration)
            .await
            .unwrap();

        written.assert_async().await;
        let body =
            quick_xml::se::to_string_with_root("LifecycleConfiguration", &configuration).unwrap();
        assert_eq!(xml_leaves(&body), xml_leaves(RECORDED_LIFECYCLE));
    }

    /// A rule element this model doesn't know would be lost on the way back, so reading it fails
    /// instead, with S3's success status.
    #[tokio::test]
    async fn a_lifecycle_rule_with_an_unknown_element_is_not_read() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/bucket-st")
                    .query_param_exists("lifecycle");
                then.status(200).body(
                    "<LifecycleConfiguration><Rule><ID>new</ID><Filter/><Status>Enabled</Status><FutureAction><Days>1</Days></FutureAction></Rule></LifecycleConfiguration>",
                );
            })
            .await;

        let error = client(&server)
            .get_bucket_lifecycle_configuration("bucket-st")
            .await
            .expect_err("an unknown element is refused");

        assert!(
            matches!(
                error.error,
                Some(ErrorData::HttpResponseError {
                    http_status: 200,
                    ..
                })
            ),
            "{error:?}"
        );
    }

    /// A rule someone else added for every object, with an empty `Filter`, is written back with
    /// it. Without a `Filter` or `Prefix` S3 refuses the whole configuration.
    #[tokio::test]
    async fn a_rule_with_an_empty_filter_is_written_back_with_it() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/bucket-st")
                    .query_param_exists("lifecycle");
                then.status(200).body(
                    "<LifecycleConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Rule><ID>everything</ID><Filter/><Status>Enabled</Status><Expiration><Days>400</Days></Expiration></Rule></LifecycleConfiguration>",
                );
            })
            .await;
        let written = server
            .mock_async(|when, then| {
                when.method(PUT)
                    .path("/bucket-st")
                    .query_param_exists("lifecycle")
                    .body_contains("<Filter/>");
                then.status(200);
            })
            .await;
        let client = client(&server);

        let configuration = client
            .get_bucket_lifecycle_configuration("bucket-st")
            .await
            .unwrap();
        assert_eq!(
            configuration.rules[0].filter,
            Some(LifecycleRuleFilter::default())
        );
        client
            .put_bucket_lifecycle_configuration("bucket-st", &configuration)
            .await
            .unwrap();

        written.assert_async().await;
    }

    /// An element next to the rules that this model doesn't know would be lost on the way back
    /// too, so reading it fails.
    #[tokio::test]
    async fn a_lifecycle_configuration_with_an_unknown_element_is_not_read() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/bucket-st")
                    .query_param_exists("lifecycle");
                then.status(200).body(
                    "<LifecycleConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Rule><ID>new</ID><Filter/><Status>Enabled</Status><Expiration><Days>1</Days></Expiration></Rule><FutureSetting>on</FutureSetting></LifecycleConfiguration>",
                );
            })
            .await;

        let error = client(&server)
            .get_bucket_lifecycle_configuration("bucket-st")
            .await
            .expect_err("an unknown element is refused");

        assert!(
            matches!(
                error.error,
                Some(ErrorData::HttpResponseError {
                    http_status: 200,
                    ..
                })
            ),
            "{error:?}"
        );
    }

    /// S3's answer to a lifecycle write the caller's policy doesn't allow (recorded; account,
    /// role and bucket renamed).
    const RECORDED_LIFECYCLE_ACCESS_DENIED: &str = "<Error><Code>AccessDenied</Code><Message>User: arn:aws:sts::123456789012:assumed-role/app-management/session is not authorized to perform: s3:PutLifecycleConfiguration on resource: \"arn:aws:s3:::bucket-st\" because no identity-based policy allows the s3:PutLifecycleConfiguration action</Message><RequestId>WX5MS0RPRW45ZACR</RequestId><HostId>0grQHP2pocA+V1WJHZRxkdBegYDyctgCsxpw01RIsxh1TCaoOGlwoDjTShnedz/+FCAc7HranB0=</HostId></Error>";

    /// A denial keeps S3's message, which names the denied action and the caller.
    #[tokio::test]
    async fn a_denied_lifecycle_write_keeps_s3s_message() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(PUT)
                    .path("/bucket-st")
                    .query_param_exists("lifecycle");
                then.status(403)
                    .header("content-type", "application/xml")
                    .body(RECORDED_LIFECYCLE_ACCESS_DENIED);
            })
            .await;

        let error = client(&server)
            .put_bucket_lifecycle_configuration("bucket-st", &zero_day_expiration())
            .await
            .expect_err("denied");

        assert!(
            matches!(
                error.error,
                Some(ErrorData::RemoteAccessDenied { ref resource_name, .. })
                    if resource_name == "bucket-st"
            ),
            "{error:?}"
        );
        let rejection = error.source.as_deref().expect("S3's rejection");
        assert_eq!(rejection.code, "REMOTE_REQUEST_REJECTED");
        assert!(!rejection.internal);
        assert_eq!(
            rejection.message,
            "S3 rejected the request (AccessDenied): User: \
             arn:aws:sts::123456789012:assumed-role/app-management/session is not authorized to \
             perform: s3:PutLifecycleConfiguration on resource: \"arn:aws:s3:::bucket-st\" \
             because no identity-based policy allows the s3:PutLifecycleConfiguration action"
        );
    }

    /// A configuration that arrives cut off is a failed request, not one the client can't
    /// read: callers retry it instead of leaving the bucket as it is.
    #[tokio::test]
    async fn a_lifecycle_configuration_cut_off_in_transit_is_a_failed_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request).await;
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\n<LifecycleConfiguration><Rule>")
                    .await
                    .unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let credentials = AwsCredentialProvider::from_config_sync(AwsClientConfig {
            account_id: "123456789012".into(),
            region: "eu-west-1".into(),
            credentials: AwsCredentials::AccessKeys {
                access_key_id: "test-access".into(),
                secret_access_key: "test-secret".into(),
                session_token: None,
            },
            service_overrides: Some(AwsServiceOverrides {
                endpoints: HashMap::from([("s3".into(), format!("http://{address}"))]),
            }),
        });
        let client = S3Client::new(Client::builder().no_proxy().build().unwrap(), credentials);

        let error = client
            .get_bucket_lifecycle_configuration("bucket-st")
            .await
            .expect_err("the body was cut off");

        assert!(
            matches!(error.error, Some(ErrorData::HttpRequestFailed { .. })),
            "{error:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_bucket_without_a_lifecycle_configuration_is_not_found() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/bucket-st")
                    .query_param_exists("lifecycle");
                then.status(404)
                    .header("content-type", "application/xml")
                    .body(NO_LIFECYCLE_RESPONSE);
            })
            .await;

        let error = client(&server)
            .get_bucket_lifecycle_configuration("bucket-st")
            .await
            .expect_err("no configuration");

        assert!(
            matches!(error.error, Some(ErrorData::RemoteResourceNotFound { .. })),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn s3_rejection_is_shown_to_users_with_s3s_own_message() {
        let server = MockServer::start_async().await;
        let lifecycle = server
            .mock_async(|when, then| {
                when.method(PUT)
                    .path("/bucket-st")
                    .query_param_exists("lifecycle");
                then.status(400)
                    .header("content-type", "application/xml")
                    .body(INVALID_LIFECYCLE_RESPONSE);
            })
            .await;

        let error = client(&server)
            .put_bucket_lifecycle_configuration("bucket-st", &zero_day_expiration())
            .await
            .expect_err("S3 rejects a 0-day expiration");
        // The transport retries the 400 before giving up, so S3 may see it more than once.
        assert!(lifecycle.hits_async().await >= 1);

        assert_eq!(error.code, "REMOTE_REQUEST_REJECTED");
        assert_eq!(
            error.message,
            "S3 rejected the request (InvalidArgument): 'Days' for Expiration action must be a positive integer"
        );
        assert!(!error.internal, "S3's message is safe to show: {error:?}");
        // Retryability is inherited from the transport error, so retry behavior is unchanged.
        assert!(error.retryable);
        assert!(matches!(
            error.error,
            Some(ErrorData::RemoteRequestRejected {
                http_status: 400,
                ref provider_code,
                ..
            }) if provider_code == "InvalidArgument"
        ));

        // The user-facing layer carries none of the raw exchange.
        let mut shown = serde_json::to_value(&error).expect("serialize error");
        shown
            .as_object_mut()
            .expect("error is an object")
            .remove("source");
        let shown = shown.to_string();
        assert!(!shown.contains("LifecycleConfiguration"), "{shown}");
        assert!(!shown.contains("ArgumentValue"), "{shown}");

        // The raw request and response stay in the internal transport error underneath.
        let transport = error.source.as_deref().expect("transport error is kept");
        assert_eq!(transport.code, "HTTP_RESPONSE_ERROR");
        assert!(transport.internal);
        let context = transport.context.as_ref().expect("transport context");
        assert_eq!(context["http_status"], 400);
        assert_eq!(context["http_response_text"], INVALID_LIFECYCLE_RESPONSE);
        assert!(context["http_request_text"]
            .as_str()
            .expect("request body is kept for debugging")
            .contains("<Days>0</Days>"));
    }

    #[tokio::test]
    async fn emptying_a_bucket_falls_back_when_s3_rejects_listing_versions() {
        let server = MockServer::start_async().await;
        let versions = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/bucket-st")
                    .query_param_exists("versions");
                then.status(400).body(
                    "<Error><Code>InvalidArgument</Code><Message>Versioning is not enabled</Message></Error>",
                );
            })
            .await;
        let objects = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/bucket-st")
                    .query_param("list-type", "2");
                then.status(200).body(
                    "<ListBucketResult><Name>bucket-st</Name><MaxKeys>1000</MaxKeys><KeyCount>0</KeyCount><IsTruncated>false</IsTruncated></ListBucketResult>",
                );
            })
            .await;

        client(&server)
            .empty_bucket("bucket-st")
            .await
            .expect("a rejected version listing falls back to listing objects");

        assert!(versions.hits_async().await >= 1);
        objects.assert_hits_async(1).await;
    }

    async fn tagging_response(status: u16, body: &'static str) -> Result<HashMap<String, String>> {
        let server = MockServer::start_async().await;
        let tagging = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/bucket-st")
                    .query_param_exists("tagging");
                then.status(status).body(body);
            })
            .await;
        let result = client(&server).get_bucket_tagging("bucket-st").await;
        assert!(tagging.hits_async().await >= 1);
        result
    }

    #[tokio::test]
    async fn bucket_tags_are_read_from_the_tag_set() {
        let tags = tagging_response(
            200,
            r#"<?xml version="1.0" encoding="UTF-8"?><Tagging xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><TagSet><Tag><Key>deployment</Key><Value>acme</Value></Tag><Tag><Key>resource</Key><Value>data</Value></Tag></TagSet></Tagging>"#,
        )
        .await
        .expect("tags are read");

        assert_eq!(
            tags,
            HashMap::from([
                ("deployment".to_string(), "acme".to_string()),
                ("resource".to_string(), "data".to_string()),
            ])
        );
    }

    /// A bucket without tags must read as "exists, no tags", not as a missing bucket: callers
    /// decide from this whether a bucket with their name was made by someone else.
    #[tokio::test]
    async fn untagged_bucket_reads_as_empty_tags_not_missing() {
        let tags = tagging_response(
            404,
            "<Error><Code>NoSuchTagSet</Code><Message>The TagSet does not exist</Message><BucketName>bucket-st</BucketName></Error>",
        )
        .await
        .expect("an untagged bucket exists");

        assert!(tags.is_empty());
    }

    /// A 404 without S3's explanation could be an untagged bucket, so it must not read as a
    /// missing one: that would let a caller create (and so adopt) the existing bucket.
    #[tokio::test]
    async fn unexplained_404_is_a_retryable_error_not_a_missing_bucket() {
        for body in [
            "",
            "not found",
            "<Error><Code>SomethingElse</Code><Message>?</Message></Error>",
        ] {
            let error = tagging_response(404, body)
                .await
                .expect_err("an unexplained 404 is an error");

            assert!(
                !matches!(error.error, Some(ErrorData::RemoteResourceNotFound { .. })),
                "body {body:?}: {error:?}"
            );
            assert!(error.retryable, "body {body:?}: {error:?}");
        }
    }

    #[tokio::test]
    async fn missing_bucket_tagging_is_not_found() {
        let error = tagging_response(
            404,
            "<Error><Code>NoSuchBucket</Code><Message>The specified bucket does not exist</Message><BucketName>bucket-st</BucketName></Error>",
        )
        .await
        .expect_err("the bucket does not exist");

        assert!(matches!(
            error.error,
            Some(ErrorData::RemoteResourceNotFound { .. })
        ));
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
