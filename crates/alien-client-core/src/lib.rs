pub mod error;
pub mod identity;
pub mod interceptor;
pub mod request_utils;
#[cfg(not(target_arch = "wasm32"))]
pub mod runtime_credentials;
#[cfg(not(target_arch = "wasm32"))]
pub mod runtime_proofs;
#[cfg(feature = "test-utils")]
pub mod testing;

// Re-export commonly used types for convenience
pub use error::{in_context, Error, ErrorData, Result};
pub use request_utils::{
    handle_json_response, handle_no_response, handle_xml_response, redact_request_body,
    redact_response_body, redact_secret_bodies, InterceptedRequestBuilder, RequestBuilderExt,
    RetriableRequestBuilder,
};
