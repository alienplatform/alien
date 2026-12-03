use std::collections::HashMap;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use alien_core::{
    AlienEvent, DeploymentStatus, EventBus, EventChange, EventHandler, EventState, Platform,
    PushProgress, ResourceLifecycle, ResourceStatus, StackResourceState,
};
use alien_error::{AlienError, AlienErrorData, GenericError};
use async_trait::async_trait;
use comfy_table::{
    modifiers::UTF8_ROUND_CORNERS, presets::UTF8_FULL_CONDENSED, Attribute, Cell, Color,
    ContentArrangement, Table,
};
use console::{measure_text_width, style, truncate_str, Term};
use indexmap::IndexMap;
use serde_json::Value;

// ---------------------------------------------------------------------------
// Shared utilities
// ---------------------------------------------------------------------------

pub fn supports_ansi() -> bool {
    io::stdout().is_terminal() && io::stderr().is_terminal()
}

pub fn heading(message: &str) -> String {
    if supports_ansi() {
        style(message).bold().cyan().to_string()
    } else {
        message.to_string()
    }
}

pub fn highlighted_value(value: &str) -> String {
    if supports_ansi() {
        style(value).bold().cyan().to_string()
    } else {
        value.to_string()
    }
}

pub fn contextual_heading(action: &str, subject: &str, contexts: &[(&str, &str)]) -> String {
    let action = if supports_ansi() {
        style(action).bold().to_string()
    } else {
        action.to_string()
    };

    let mut rendered = format!("{action} {}", highlighted_value(subject));
    for (connector, value) in contexts {
        rendered.push(' ');
        rendered.push_str(connector);
        rendered.push(' ');
        rendered.push_str(&highlighted_value(value));
    }

    rendered
}

pub fn print_cli_banner(current_dir: &Path) {
    let cwd = abbreviate_home(current_dir);
    let glyph = ["  .-^-.", " (o u o)", "  \\_=_/"];
    let title = if supports_ansi() {
        style(format!("Alien CLI v{}", crate::CLI_VERSION))
            .bold()
            .to_string()
    } else {
        format!("Alien CLI v{}", crate::CLI_VERSION)
    };
    let rows = [
        (glyph[0], title),
        (glyph[1], dim_label("Ship into your customer's cloud")),
        (glyph[2], dim_label(&cwd)),
    ];

    for (raw_glyph, text) in rows {
        let padded_glyph = format!("{raw_glyph:<8}");
        let rendered_glyph = if supports_ansi() {
            style(padded_glyph).green().bold().to_string()
        } else {
            padded_glyph
        };
        println!("{rendered_glyph} {text}");
    }
    println!();
}

pub fn make_table(headers: &[&str]) -> Table {
    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    table.apply_modifier(UTF8_ROUND_CORNERS);
    table.set_content_arrangement(ContentArrangement::Dynamic);
    let header_cells: Vec<Cell> = headers
        .iter()
        .map(|header| {
            let cell = Cell::new(*header).add_attribute(Attribute::Bold);
            if supports_ansi() {
                cell.fg(Color::Cyan)
            } else {
                cell
            }
        })
        .collect();
    table.set_header(header_cells);
    table
}

pub fn print_table(table: Table) {
    println!("{table}");
}

pub fn status_cell(status: &str) -> Cell {
    let normalized = status.to_ascii_lowercase();
    let cell = Cell::new(status);
    if !supports_ansi() {
        return cell;
    }

    if normalized.contains("running")
        || normalized.contains("ready")
        || normalized.contains("success")
        || normalized.contains("active")
    {
        cell.fg(Color::Green)
    } else if normalized.contains("failed") || normalized.contains("error") {
        cell.fg(Color::Red)
    } else if normalized.contains("pending")
        || normalized.contains("queued")
        || normalized.contains("provision")
        || normalized.contains("updating")
        || normalized.contains("deleting")
    {
        cell.fg(Color::Yellow)
    } else {
        cell.fg(Color::Cyan)
    }
}

fn abbreviate_home(path: &Path) -> String {
    let display = path.display().to_string();
    let home = std::env::var("HOME").ok();

    match home {
        Some(home) if display.starts_with(&home) => format!("~{}", &display[home.len()..]),
        _ => display,
    }
}

pub fn success_line(message: &str) -> String {
    if supports_ansi() {
        format!("{} {}", style("> Success!").cyan(), message)
    } else {
        format!("> Success! {message}")
    }
}

pub fn dim_label(label: &str) -> String {
    if supports_ansi() {
        style(label).dim().to_string()
    } else {
        label.to_string()
    }
}

pub fn accent(value: &str) -> String {
    if supports_ansi() {
        style(value).cyan().to_string()
    } else {
        value.to_string()
    }
}

pub fn command(value: &str) -> String {
    if supports_ansi() {
        style(value).bold().to_string()
    } else {
        value.to_string()
    }
}

/// A setup-required message that removes data carries the warning after the error's own prefix;
/// the warning goes first, as its own lines, then the rest.
fn lead_with_data_warning(message: &str) -> String {
    let heading = alien_preflights::compatibility::DATA_WARNING_HEADING;
    let Some(start) = message.find(heading) else {
        return message.to_string();
    };
    if start == 0 {
        return message.to_string();
    }
    let (prefix, from_heading) = message.split_at(start);
    let (block, rest) = from_heading
        .split_once("\n\n")
        .unwrap_or((from_heading, ""));
    format!("{block}\n\n{prefix}{rest}")
}

pub fn render_human_error<T>(error: &AlienError<T>) -> String
where
    T: AlienErrorData + Clone + std::fmt::Debug + serde::Serialize,
{
    let report = error.human_report();
    // Messages quote text from manifests, stacks and cloud responses.
    let message = alien_preflights::escape_for_display(&lead_with_data_warning(&report.message));
    let mut rendered = if supports_ansi() {
        style(message).red().to_string()
    } else {
        message
    };

    if !report.causes.is_empty() {
        rendered.push('\n');
        rendered.push_str("Cause:");
        for cause in report.causes {
            rendered.push('\n');
            rendered.push_str(&format!(
                "  - {}",
                alien_preflights::escape_for_display(&cause.message).replace('\n', "\n    ")
            ));
        }
    }

    let failed_checks = find_failed_checks(error);
    if !failed_checks.is_empty() {
        rendered.push('\n');
        rendered.push_str("Failed checks:");
        for check in failed_checks {
            rendered.push('\n');
            // A message can span lines; keep them under its bullet.
            rendered.push_str(&format!(
                "  - {}",
                alien_preflights::escape_for_display(&check).replace('\n', "\n    ")
            ));
        }
    }

    if let Some(build_output) = find_build_output(error) {
        rendered.push('\n');
        rendered.push_str("Build output:");
        rendered.push('\n');
        rendered.push_str(&build_output);
    }

    let failed_resources = find_failed_resources(error);
    if !failed_resources.is_empty() {
        rendered.push('\n');
        rendered.push_str("Failed resources:");
        for failure in failed_resources {
            rendered.push('\n');
            rendered.push_str(&format!("  - {failure}"));
        }
    }

    if let Some(hint) = report.hint {
        rendered.push('\n');
        rendered.push_str("Next:");
        rendered.push('\n');
        rendered.push_str(&format!("  {hint}"));
    }

    if let Some(request_id) = find_request_id(error) {
        rendered.push('\n');
        rendered.push_str(&format!("(request id: {request_id})"));
    }

    rendered
}

fn find_request_id<T>(error: &AlienError<T>) -> Option<String>
where
    T: AlienErrorData + Clone + std::fmt::Debug + serde::Serialize,
{
    request_id_from_context(error.context.as_ref())
        .or_else(|| error.source.as_deref().and_then(find_request_id_generic))
}

fn find_request_id_generic(error: &AlienError<GenericError>) -> Option<String> {
    request_id_from_context(error.context.as_ref())
        .or_else(|| error.source.as_deref().and_then(find_request_id_generic))
}

fn find_build_output<T>(error: &AlienError<T>) -> Option<String>
where
    T: AlienErrorData + Clone + std::fmt::Debug + serde::Serialize,
{
    build_output_from_context(error.context.as_ref())
        .or_else(|| error.source.as_deref().and_then(find_build_output_generic))
}

fn find_build_output_generic(error: &AlienError<GenericError>) -> Option<String> {
    build_output_from_context(error.context.as_ref())
        .or_else(|| error.source.as_deref().and_then(find_build_output_generic))
}

fn build_output_from_context(context: Option<&Value>) -> Option<String> {
    let context = context?;
    context
        .get("buildOutput")
        .or_else(|| context.get("build_output"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .filter(|value| !value.trim().is_empty())
        .map(ToString::to_string)
}

/// Every error message of the preflight results carried by the first error in the chain that
/// has any: a validation failure's own message only counts them.
fn find_failed_checks<T>(error: &AlienError<T>) -> Vec<String>
where
    T: AlienErrorData + Clone + std::fmt::Debug + serde::Serialize,
{
    let own = failed_checks_from_context(error.context.as_ref());
    if !own.is_empty() {
        return own;
    }
    error
        .source
        .as_deref()
        .map(find_failed_checks_generic)
        .unwrap_or_default()
}

fn find_failed_checks_generic(error: &AlienError<GenericError>) -> Vec<String> {
    let own = failed_checks_from_context(error.context.as_ref());
    if !own.is_empty() {
        return own;
    }
    error
        .source
        .as_deref()
        .map(find_failed_checks_generic)
        .unwrap_or_default()
}

fn failed_checks_from_context(context: Option<&Value>) -> Vec<String> {
    context
        .and_then(|context| context.get("results"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|result| result.get("errors").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_str)
        .map(ToString::to_string)
        .collect()
}

fn request_id_from_context(context: Option<&Value>) -> Option<String> {
    let context = context?;
    context
        .get("requestId")
        .or_else(|| context.get("request_id"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(ToString::to_string)
}

/// `resource: root cause` for each resource of the first error in the chain that lists failed
/// resources: a deployment failure's own message only counts them.
fn find_failed_resources<T>(error: &AlienError<T>) -> Vec<String>
where
    T: AlienErrorData + Clone + std::fmt::Debug + serde::Serialize,
{
    let own = failed_resources_from_context(error.context.as_ref());
    if !own.is_empty() {
        return own;
    }
    error
        .source
        .as_deref()
        .map(find_failed_resources)
        .unwrap_or_default()
}

/// The failed resources in a deployment failure's context, each with its root cause.
pub(crate) fn failed_resources_from_context(context: Option<&Value>) -> Vec<String> {
    context
        .and_then(|context| context.get("resource_errors"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|failure| {
            let resource_id = failure.get("resourceId").and_then(Value::as_str)?;
            let cause = root_cause_message(failure.get("error")?)?;
            Some(format!("{resource_id}: {cause}"))
        })
        .collect()
}

/// Walk the source chain of a serialized AlienError to find the root cause message.
/// Keeps mapped quota guidance; otherwise prefers the deepest non-internal error.
/// Falls back to the deepest error overall.
pub(crate) fn root_cause_message(error: &Value) -> Option<String> {
    let mut deepest_non_internal: Option<&str> = None;
    let mut deepest: Option<&str> = None;
    let mut current = error;

    loop {
        let msg = current.get("message").and_then(|v| v.as_str());
        let is_internal = current
            .get("internal")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        if let Some(m) = msg {
            // The mapped error adds the provider quota ID, scope and increase link.
            // Its raw provider source has less actionable information.
            if !is_internal
                && current.get("code").and_then(Value::as_str) == Some("CLOUD_QUOTA_EXCEEDED")
            {
                return Some(m.to_owned());
            }
            deepest = Some(m);
            if !is_internal {
                deepest_non_internal = Some(m);
            }
        }

        match current.get("source") {
            Some(source) if source.is_object() => current = source,
            _ => break,
        }
    }

    deepest_non_internal.or(deepest).map(ToOwned::to_owned)
}

#[cfg(test)]
mod event_tests {
    #[test]
    fn the_data_warning_leads_the_error_on_its_own_lines() {
        let message = "Update the existing installation before retrying this deployment: This update removes data resources:\n- Database 'db' is removed.\n\nFrozen resource 'db' was removed";
        assert_eq!(
            lead_with_data_warning(message),
            "This update removes data resources:\n- Database 'db' is removed.\n\nUpdate the existing installation before retrying this deployment: Frozen resource 'db' was removed"
        );
        assert_eq!(lead_with_data_warning("plain"), "plain");
    }

    use super::*;
    use alien_aws_clients::{
        s3::{
            LifecycleConfiguration, LifecycleExpiration, LifecycleRule, LifecycleRuleFilter,
            LifecycleRuleStatus, S3Api, S3Client,
        },
        AwsCredentialProvider,
    };
    use alien_error::Context;
    use std::collections::HashMap;

    #[test]
    fn saved_quota_race_retains_provider_identity_and_increase_link() {
        let error: AlienError =
            serde_json::from_str(include_str!("fixtures/aws-igw-quota-race-error.json"))
                .expect("redacted real deployment failure");
        let rendered = render_human_error(&error);
        assert!(rendered.contains("default-network: Cloud quota exceeded: Internet gateways per Region (L-A4707A72, eu-west-1)"), "{rendered}");
        assert!(rendered.contains("Request an increase: https://eu-west-1.console.aws.amazon.com/servicequotas/home?region=eu-west-1#!/services/vpc/quotas/L-A4707A72"), "{rendered}");
        assert!(
            !rendered.contains("Failed to create Internet Gateway"),
            "{rendered}"
        );
    }

    /// `deployments get` renders the stored deployment error. A deployment failure's own
    /// message only counts the failed resources, so each one is listed with its root cause.
    #[test]
    fn render_human_error_names_each_failed_resource() {
        let cause = AlienError::new(crate::error::ErrorData::ValidationError {
            field: "image".to_string(),
            message: "the image was not found".to_string(),
        })
        .into_generic();
        let failed = |resource_id: &str| alien_deployment::ResourceError {
            resource_id: resource_id.to_string(),
            resource_type: "container".to_string(),
            error: Some(cause.clone()),
        };
        let stored = serde_json::to_value(
            AlienError::new(alien_deployment::ErrorData::DeploymentFailed {
                resource_errors: vec![failed("api"), failed("worker")],
                total_resources: 10,
                failed_resources: 2,
                interrupted_resources: 4,
            })
            .into_generic(),
        )
        .expect("serialize the deployment error");
        let error: AlienError =
            serde_json::from_value(stored).expect("deserialize the stored deployment error");
        let listed = "Failed resources:\n  - api: Validation failed for image: the image was not found\n  - worker: Validation failed for image: the image was not found";

        let rendered = render_human_error(&error);
        assert!(rendered.contains(listed), "{rendered}");

        // `alien deploy` wraps the state's error in its own summary of the failed phase.
        let deploy_error = Err::<(), _>(error)
            .context(crate::error::ErrorData::DeploymentFailed {
                message: "provisioning failed".to_string(),
            })
            .unwrap_err();
        let rendered = render_human_error(&deploy_error);
        assert!(rendered.contains(listed), "{rendered}");
    }

    /// A resource that failed because S3 rejected the request is listed with S3's own reason,
    /// not the generic HTTP status of the transport error underneath it. The error is produced
    /// by the real S3 client from the response S3 returns for a lifecycle rule with `Days` 0,
    /// and wrapped the way the storage controller wraps it.
    #[tokio::test]
    async fn render_human_error_lists_s3s_reason_for_a_rejected_resource() {
        let server = httpmock::MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PUT)
                    .path("/bucket-st")
                    .query_param_exists("lifecycle");
                then.status(400).body(
                    "<Error><Code>InvalidArgument</Code><Message>'Days' for Expiration action must be a positive integer</Message><ArgumentName>Days</ArgumentName><ArgumentValue>0</ArgumentValue></Error>",
                );
            })
            .await;
        let s3 = S3Client::new(
            reqwest::Client::new(),
            AwsCredentialProvider::from_config_sync(alien_core::AwsClientConfig {
                account_id: "123456789012".into(),
                region: "eu-west-1".into(),
                credentials: alien_core::AwsCredentials::AccessKeys {
                    access_key_id: "test-access".into(),
                    secret_access_key: "test-secret".into(),
                    session_token: None,
                },
                service_overrides: Some(alien_core::AwsServiceOverrides {
                    endpoints: HashMap::from([("s3".into(), server.base_url())]),
                }),
            }),
        );
        let lifecycle = LifecycleConfiguration::builder()
            .rules(vec![LifecycleRule::builder()
                .id("Rule1".to_string())
                .status(LifecycleRuleStatus::Enabled)
                .filter(LifecycleRuleFilter::builder().build())
                .expiration(LifecycleExpiration::builder().days(0).build())
                .build()])
            .build();
        let resource_error = s3
            .put_bucket_lifecycle_configuration("bucket-st", &lifecycle)
            .await
            .context(alien_infra::ErrorData::CloudPlatformError {
                message: "Failed to configure lifecycle rules for S3 bucket 'bucket-st'"
                    .to_string(),
                resource_id: Some("st".to_string()),
            })
            .expect_err("S3 rejects a 0-day expiration")
            .into_generic();
        let stored = serde_json::to_value(
            AlienError::new(alien_deployment::ErrorData::DeploymentFailed {
                resource_errors: vec![alien_deployment::ResourceError {
                    resource_id: "st".to_string(),
                    resource_type: "storage".to_string(),
                    error: Some(resource_error),
                }],
                total_resources: 7,
                failed_resources: 1,
                interrupted_resources: 0,
            })
            .into_generic(),
        )
        .expect("serialize the deployment error");
        let error: AlienError =
            serde_json::from_value(stored).expect("deserialize the stored deployment error");

        let rendered = render_human_error(&error);

        assert!(
            rendered.contains("Failed resources:\n  - st: S3 rejected the request (InvalidArgument): 'Days' for Expiration action must be a positive integer"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("Request failed with HTTP 400"),
            "{rendered}"
        );
    }

    #[test]
    fn render_human_error_leaves_regular_errors_unchanged() {
        let error = AlienError::new(crate::error::ErrorData::ValidationError {
            field: "platform".to_string(),
            message: "unknown platform".to_string(),
        });

        let rendered = render_human_error(&error);

        assert_eq!(rendered, "Validation failed for platform: unknown platform");
    }

    #[test]
    fn render_human_error_lists_every_failed_preflight_check() {
        let check = |description: &str, errors: &[&str]| alien_preflights::CheckResult {
            code: None,
            status: None,
            check_description: Some(description.to_string()),
            success: errors.is_empty(),
            errors: errors.iter().map(ToString::to_string).collect(),
            warnings: Vec::new(),
            quota_results: Vec::new(),
        };
        let error = Err::<(), _>(AlienError::new(
            alien_preflights::error::ErrorData::ValidationFailed {
                error_count: 3,
                warning_count: 0,
                results: vec![
                    check(
                        "Inputs are provided",
                        &["Input 'apiKey' is not deployer-provided"],
                    ),
                    check("Sandboxes build", &[]),
                    check("Input patterns", &["Input 'region' must match:\n^[a-z]+$"]),
                    check(
                        "Sandbox lifecycle",
                        &["A source-built sandbox must be Live"],
                    ),
                    check(
                        "Extension names",
                        &["Extension name 'acme\u{1b}[2J' must start with a lowercase letter"],
                    ),
                ],
            },
        ))
        .context(crate::error::ErrorData::ConfigurationError {
            message: "Stack validation failed".to_string(),
        })
        .unwrap_err();

        let rendered = render_human_error(&error);

        assert!(
            rendered.contains(
                "Failed checks:\n  - Input 'apiKey' is not deployer-provided\n  - Input 'region' must match:\n    ^[a-z]+$\n  - A source-built sandbox must be Live\n  - Extension name 'acme\\u{1b}[2J' must start with a lowercase letter"
            ),
            "{rendered}"
        );
    }

    /// The message and its causes quote text from manifests and stacks, so they print with
    /// their control and bidi characters escaped.
    #[test]
    fn render_human_error_prints_message_and_causes_escaped() {
        let error = Err::<(), _>(AlienError::new(crate::error::ErrorData::ValidationError {
            field: "name".to_string(),
            message: "'acme\u{1b}[2J' is refused".to_string(),
        }))
        .context(crate::error::ErrorData::ConfigurationError {
            message: "Extension 'acme\u{202e}' failed".to_string(),
        })
        .unwrap_err();

        let rendered = render_human_error(&error);

        assert!(!rendered.contains("\u{1b}[2J"), "{rendered:?}");
        assert!(!rendered.contains('\u{202e}'), "{rendered:?}");
        assert!(
            rendered.contains("Extension 'acme\\u{202e}' failed"),
            "{rendered}"
        );
        assert!(
            rendered.contains("'acme\\u{1b}[2J' is refused"),
            "{rendered}"
        );
    }

    #[test]
    fn render_human_error_prints_build_output() {
        let error = AlienError::new(alien_build::error::ErrorData::ImageBuildFailed {
            resource_name: "api".to_string(),
            reason: "cargo zigbuild failed".to_string(),
            build_output: Some("error[E0308]: mismatched types".to_string()),
        });

        let rendered = render_human_error(&error);

        assert!(rendered.contains("Failed to build container image for resource 'api'"));
        assert!(rendered.contains("Build output:\nerror[E0308]: mismatched types"));
    }

    #[test]
    fn render_human_error_prints_build_output_from_wrapped_source() {
        let source = AlienError::new(alien_build::error::ErrorData::ImageBuildFailed {
            resource_name: "api".to_string(),
            reason: "cargo zigbuild failed".to_string(),
            build_output: Some("compiler said no".to_string()),
        });
        let error = Err::<(), _>(source)
            .context(crate::error::ErrorData::BuildFailed)
            .unwrap_err();

        let rendered = render_human_error(&error);

        assert_eq!(rendered.matches("Build output:").count(), 1);
        assert!(rendered.contains("Build output:\ncompiler said no"));
    }

    #[test]
    fn render_human_error_skips_empty_build_output() {
        let error = AlienError::new(alien_build::error::ErrorData::ImageBuildFailed {
            resource_name: "api".to_string(),
            reason: "cargo zigbuild failed".to_string(),
            build_output: Some("   ".to_string()),
        });

        let rendered = render_human_error(&error);

        assert!(!rendered.contains("Build output:"));
    }

    #[test]
    fn render_human_error_prints_request_id_from_context() {
        let mut error = AlienError::new(crate::error::ErrorData::ApiRequestFailed {
            message: "Workspace mismatch".to_string(),
            url: Some("https://api.alien.dev/v1/projects".to_string()),
        });
        error.context = Some(serde_json::json!({ "requestId": "req_123" }));

        let rendered = render_human_error(&error);

        assert!(rendered.contains("(request id: req_123)"));
    }

    #[test]
    fn render_human_error_prints_request_id_from_source_context() {
        let mut source = AlienError::new(GenericError {
            message: "Workspace mismatch".to_string(),
        });
        source.context = Some(serde_json::json!({ "requestId": "req_123" }));
        let error = Err::<(), _>(source)
            .context(crate::error::ErrorData::ApiRequestFailed {
                message: "Failed to list projects".to_string(),
                url: None,
            })
            .unwrap_err();

        let rendered = render_human_error(&error);

        assert!(rendered.contains("(request id: req_123)"));
    }

    #[tokio::test]
    async fn manager_http_error_reaches_human_output_with_recovery_context() {
        let response = http::Response::builder()
            .status(400)
            .header("x-request-id", "req_recovery_456")
            .body(
                serde_json::json!({
                    "code": "DEPLOYMENT_OPERATION_NOT_ALLOWED",
                    "message": "The deployment cannot be redeployed from this state",
                    "hint": "Retry the desired release or pin a different release",
                    "retryable": false,
                    "internal": false,
                    "httpStatusCode": 400
                })
                .to_string(),
            )
            .expect("test response should build");
        let error = alien_manager_api::convert_sdk_error(
            alien_manager_api::Error::UnexpectedResponse(reqwest::Response::from(response)),
        )
        .await;
        let rendered = render_human_error(&error);

        assert!(rendered.contains("The deployment cannot be redeployed from this state"));
        assert!(rendered.contains("Retry the desired release or pin a different release"));
        assert!(rendered.contains("(request id: req_recovery_456)"));
        assert!(!rendered.contains("Unexpected response"));
    }
}

// ---------------------------------------------------------------------------
// LiveRegion — the core terminal renderer that replaces indicatif
// ---------------------------------------------------------------------------

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_PLACEHOLDER: &str = "{spinner}";

struct LiveRegionInner {
    term: Term,
    sections: IndexMap<String, Vec<String>>,
    rendered_count: usize,
    tick: usize,
}

/// Every live region, so a prompt can take them off the screen first.
static LIVE_REGIONS: Mutex<Vec<Weak<Mutex<LiveRegionInner>>>> = Mutex::new(Vec::new());

/// Prompts waiting for an answer. While any is, live regions draw nothing:
/// a region redraws by erasing its own last lines, which after a prompt are
/// the prompt and whatever it showed (a recovery code, a pairing code).
static WAITING_PROMPTS: AtomicUsize = AtomicUsize::new(0);

/// Keeps progress off the screen until dropped. See [`pause_progress`].
#[must_use = "progress comes back as soon as the guard is dropped"]
pub struct ProgressPaused(());

impl Drop for ProgressPaused {
    fn drop(&mut self) {
        WAITING_PROMPTS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Take live progress off the screen, and keep it off until the guard is
/// dropped, so lines printed and answers typed meanwhile stay where they are.
pub fn pause_progress() -> ProgressPaused {
    WAITING_PROMPTS.fetch_add(1, Ordering::SeqCst);
    let regions = LIVE_REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    for region in regions.iter().filter_map(Weak::upgrade) {
        let mut inner = region.lock().unwrap_or_else(|e| e.into_inner());
        if inner.rendered_count > 0 {
            let _ = inner.term.clear_last_lines(inner.rendered_count);
            inner.rendered_count = 0;
        }
    }
    ProgressPaused(())
}

impl LiveRegionInner {
    /// Clear the current live region from the terminal and write new content.
    fn render(&mut self) {
        if WAITING_PROMPTS.load(Ordering::SeqCst) > 0 {
            return;
        }
        // Collect all lines from all sections
        let lines: Vec<&str> = self
            .sections
            .values()
            .flat_map(|v| v.iter().map(String::as_str))
            .collect();

        // Clear previous output
        if self.rendered_count > 0 {
            let _ = self.term.clear_last_lines(self.rendered_count);
        }

        // Write new lines with spinner substitution
        let frame = SPINNER_FRAMES[self.tick % SPINNER_FRAMES.len()];
        let styled_frame = if supports_ansi() {
            style(frame).cyan().to_string()
        } else {
            frame.to_string()
        };

        let max_width = terminal_line_width(&self.term);

        for line in &lines {
            let output =
                truncate_to_width(&line.replace(SPINNER_PLACEHOLDER, &styled_frame), max_width);
            let _ = self.term.write_line(&output);
        }
        let _ = self.term.flush();
        self.rendered_count = lines.len();
    }
}

pub struct LiveRegion {
    inner: Arc<Mutex<LiveRegionInner>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl LiveRegion {
    pub fn new() -> Self {
        let inner = Arc::new(Mutex::new(LiveRegionInner {
            term: Term::stderr(),
            sections: IndexMap::new(),
            rendered_count: 0,
            tick: 0,
        }));
        {
            let mut regions = LIVE_REGIONS.lock().unwrap_or_else(|e| e.into_inner());
            regions.retain(|region| region.strong_count() > 0);
            regions.push(Arc::downgrade(&inner));
        }

        let stop = Arc::new(AtomicBool::new(false));

        // Spawn animation thread that re-renders every 120ms
        let thread_inner = Arc::clone(&inner);
        let thread_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(120));
                if thread_stop.load(Ordering::Relaxed) {
                    break;
                }
                let mut guard = thread_inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.tick += 1;
                // Only re-render if there's content with spinners, or if dirty
                if !guard.sections.is_empty() {
                    guard.render();
                }
            }
        });

        Self {
            inner,
            stop,
            thread: Some(thread),
        }
    }

    /// Update a named section's content. Sections are rendered in insertion order.
    pub fn set_section(&self, name: &str, lines: Vec<String>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if lines.is_empty() {
            guard.sections.shift_remove(name);
        } else {
            // Use entry API to preserve insertion order for existing keys
            match guard.sections.entry(name.to_string()) {
                indexmap::map::Entry::Occupied(mut e) => {
                    *e.get_mut() = lines;
                }
                indexmap::map::Entry::Vacant(e) => {
                    e.insert(lines);
                }
            }
        }
        guard.render();
    }

    fn line_width(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        terminal_line_width(&guard.term)
    }

    /// Print a permanent line above the live region.
    pub fn println(&self, line: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Clear live region
        if guard.rendered_count > 0 {
            let _ = guard.term.clear_last_lines(guard.rendered_count);
            guard.rendered_count = 0;
        }
        // Write permanent line
        let _ = guard.term.write_line(line);
        // Re-render live region below
        guard.render();
    }

    /// Clear all rendered content from the terminal.
    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.rendered_count > 0 {
            let _ = guard.term.clear_last_lines(guard.rendered_count);
            guard.rendered_count = 0;
        }
        guard.sections.clear();
    }
}

fn terminal_line_width(term: &Term) -> usize {
    let (_, columns) = term.size();
    usize::from(columns).saturating_sub(1).max(20)
}

fn truncate_to_width(value: &str, width: usize) -> String {
    if measure_text_width(value) <= width {
        value.to_string()
    } else {
        let tail = if width >= 4 { "..." } else { "" };
        truncate_str(value, width, tail).into_owned()
    }
}

impl Drop for LiveRegion {
    fn drop(&mut self) {
        // Signal the animation thread to stop
        self.stop.store(true, Ordering::Relaxed);
        // Wait for it to finish (max ~120ms)
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // Do NOT clear — leave the last rendered content visible on screen.
        // This is the entire point: no duplicate rendering on drop.
    }
}

// ---------------------------------------------------------------------------
// RowState — shared enum for step/resource states
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    Pending,
    Active,
    Complete,
    Failed,
    Skipped,
}

fn prefix_for_state(state: RowState) -> String {
    match state {
        RowState::Pending => dim_label("·"),
        RowState::Active => active_prefix(),
        RowState::Complete => success_prefix(),
        RowState::Failed => error_prefix(),
        RowState::Skipped => dim_label("-"),
    }
}

fn active_prefix() -> String {
    if supports_ansi() {
        style(">").cyan().bold().to_string()
    } else {
        ">".to_string()
    }
}

fn success_prefix() -> String {
    if supports_ansi() {
        style("✔").cyan().to_string()
    } else {
        "✔".to_string()
    }
}

fn error_prefix() -> String {
    if supports_ansi() {
        style("✘").red().to_string()
    } else {
        "✘".to_string()
    }
}

fn format_message(label: &str, detail: Option<&str>) -> String {
    match detail {
        Some(detail) if !detail.is_empty() => format!("{label} {detail}"),
        _ => label.to_string(),
    }
}

fn pad_display_width(value: String, width: usize) -> String {
    let current_width = measure_text_width(&value);
    if current_width >= width {
        value
    } else {
        format!("{value}{}", " ".repeat(width - current_width))
    }
}

/// Build a single display line for a step or resource row.
fn build_row_line(state: RowState, label: &str, detail: Option<&str>) -> String {
    let prefix = match state {
        RowState::Active => SPINNER_PLACEHOLDER.to_string(),
        _ => prefix_for_state(state),
    };
    let msg = format_message(label, detail);
    format!("{prefix} {msg}")
}

/// Build a text progress bar like `[=====>       ] 45%`
fn build_progress_bar_text(position: u64, total: u64, width: usize) -> String {
    if total == 0 {
        return format!("[{}]", " ".repeat(width));
    }
    let ratio = (position as f64 / total as f64).min(1.0);
    let filled = (ratio * width as f64) as usize;
    let empty = width.saturating_sub(filled).saturating_sub(1);

    if supports_ansi() {
        let bar_content = if filled >= width {
            style("=".repeat(width)).cyan().to_string()
        } else {
            format!(
                "{}{}{}",
                style("=".repeat(filled)).cyan(),
                style(">").cyan(),
                " ".repeat(empty)
            )
        };
        format!("[{bar_content}]")
    } else if filled >= width {
        format!("[{}]", "=".repeat(width))
    } else {
        format!("[{}{}>{}]", "=".repeat(filled), "", " ".repeat(empty))
    }
}

fn build_resource_progress_line(
    label: &str,
    detail: Option<&str>,
    progress: &PushProgress,
    message_width: usize,
    max_line_width: Option<usize>,
) -> String {
    let raw_msg = format_message(label, detail);

    // When totals are not yet known, show only the spinner + message
    // (no empty bar that looks stuck at 0%).
    if progress.total_bytes == 0 && progress.total_layers == 0 {
        let msg = match max_line_width {
            Some(max_line_width) => truncate_to_width(&raw_msg, max_line_width.saturating_sub(2)),
            None => raw_msg,
        };
        return format!("{SPINNER_PLACEHOLDER} {msg}");
    }

    let suffix = if progress.total_bytes > 0 {
        format!(
            "{}/{}",
            format_bytes(progress.bytes_uploaded),
            format_bytes(progress.total_bytes)
        )
    } else if progress.total_layers > 0 {
        format!("{}/{}", progress.layers_uploaded, progress.total_layers)
    } else {
        String::new()
    };

    let msg_width = match max_line_width {
        Some(max_line_width) => {
            // spinner + space, msg + space, bar + space, suffix
            let fixed_width = 2 + 1 + (24 + 2) + 1 + measure_text_width(&suffix);
            message_width.min(max_line_width.saturating_sub(fixed_width).max(8))
        }
        None => message_width,
    };
    let msg = pad_display_width(truncate_to_width(&raw_msg, msg_width), msg_width);

    let bar = build_progress_bar_text(
        if progress.total_bytes > 0 {
            progress.bytes_uploaded
        } else {
            progress.layers_uploaded as u64
        },
        if progress.total_bytes > 0 {
            progress.total_bytes
        } else {
            progress.total_layers as u64
        },
        24,
    );
    format!("{SPINNER_PLACEHOLDER} {msg} {bar} {suffix}")
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1}GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1}MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

// ---------------------------------------------------------------------------
// FixedSteps — multi-step progress tracker
// ---------------------------------------------------------------------------

struct FixedStepsResource {
    label: String,
    state: RowState,
    detail: Option<String>,
    progress: Option<PushProgress>,
}

struct FixedStepsState {
    step_labels: Vec<String>,
    step_states: Vec<RowState>,
    step_details: Vec<Option<String>>,
    resources: IndexMap<String, FixedStepsResource>,
}

impl FixedStepsState {
    fn build_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();

        for i in 0..self.step_labels.len() {
            let state = self.step_states[i];
            if matches!(state, RowState::Pending) {
                // Don't show pending steps — only show when activated
                continue;
            }
            lines.push(build_row_line(
                state,
                &self.step_labels[i],
                self.step_details[i].as_deref(),
            ));
        }

        let progress_message_width = self
            .resources
            .values()
            .filter(|resource| resource.progress.is_some())
            .map(|resource| {
                measure_text_width(&format_message(&resource.label, resource.detail.as_deref()))
            })
            .max()
            .unwrap_or(0);

        for resource in self.resources.values() {
            if let Some(progress) = &resource.progress {
                lines.push(build_resource_progress_line(
                    &resource.label,
                    resource.detail.as_deref(),
                    progress,
                    progress_message_width,
                    None,
                ));
            } else {
                lines.push(build_row_line(
                    resource.state,
                    &resource.label,
                    resource.detail.as_deref(),
                ));
            }
        }

        lines
    }
}

#[derive(Clone)]
pub struct FixedSteps {
    live: Option<Arc<LiveRegion>>,
    state: Option<Arc<Mutex<FixedStepsState>>>,
}

impl FixedSteps {
    pub fn new(step_labels: &[&str]) -> Self {
        if !supports_ansi() {
            return Self {
                live: None,
                state: None,
            };
        }

        Self {
            live: Some(Arc::new(LiveRegion::new())),
            state: Some(Arc::new(Mutex::new(FixedStepsState {
                step_labels: step_labels.iter().map(|l| (*l).to_string()).collect(),
                step_states: vec![RowState::Pending; step_labels.len()],
                step_details: vec![None; step_labels.len()],
                resources: IndexMap::new(),
            }))),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.live.is_some()
    }

    pub fn live_region(&self) -> Option<Arc<LiveRegion>> {
        self.live.clone()
    }

    fn update_live(&self) {
        if let (Some(live), Some(state)) = (&self.live, &self.state) {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            live.set_section("steps", guard.build_lines());
        }
    }

    pub fn activate(&self, index: usize, detail: Option<impl Into<String>>) {
        if let Some(state) = &self.state {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if index < guard.step_states.len() {
                guard.step_states[index] = RowState::Active;
                guard.step_details[index] = detail.map(Into::into);
            }
            drop(guard);
            self.update_live();
        }
    }

    pub fn complete(&self, index: usize, detail: Option<impl Into<String>>) {
        if let Some(state) = &self.state {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if index < guard.step_states.len() {
                guard.step_states[index] = RowState::Complete;
                guard.step_details[index] = detail.map(Into::into);
            }
            drop(guard);
            self.update_live();
        }
    }

    pub fn fail(&self, index: usize, detail: Option<impl Into<String>>) {
        if let Some(state) = &self.state {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if index < guard.step_states.len() {
                guard.step_states[index] = RowState::Failed;
                guard.step_details[index] = detail.map(Into::into);
            }
            drop(guard);
            self.update_live();
        }
    }

    pub fn skip(&self, index: usize, detail: Option<impl Into<String>>) {
        if let Some(state) = &self.state {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if index < guard.step_states.len() {
                guard.step_states[index] = RowState::Skipped;
                guard.step_details[index] = detail.map(Into::into);
            }
            drop(guard);
            self.update_live();
        }
    }

    pub fn resource_active(&self, key: &str, label: impl Into<String>, detail: Option<String>) {
        if let Some(state) = &self.state {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let entry =
                guard
                    .resources
                    .entry(key.to_string())
                    .or_insert_with(|| FixedStepsResource {
                        label: String::new(),
                        state: RowState::Pending,
                        detail: None,
                        progress: None,
                    });
            entry.label = label.into();
            entry.state = RowState::Active;
            entry.detail = detail;
            entry.progress = None;
            drop(guard);
            self.update_live();
        }
    }

    pub fn resource_complete(&self, key: &str, detail: Option<String>) {
        if let Some(state) = &self.state {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.resources.get_mut(key) {
                entry.state = RowState::Complete;
                entry.detail = detail;
                entry.progress = None;
            }
            drop(guard);
            self.update_live();
        }
    }

    pub fn resource_fail(&self, key: &str, detail: Option<String>) {
        if let Some(state) = &self.state {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.resources.get_mut(key) {
                entry.state = RowState::Failed;
                entry.detail = detail;
                entry.progress = None;
            }
            drop(guard);
            self.update_live();
        }
    }

    pub fn resource_progress(
        &self,
        key: &str,
        label: impl Into<String>,
        detail: Option<String>,
        progress: &PushProgress,
    ) {
        if let Some(state) = &self.state {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let entry =
                guard
                    .resources
                    .entry(key.to_string())
                    .or_insert_with(|| FixedStepsResource {
                        label: String::new(),
                        state: RowState::Active,
                        detail: None,
                        progress: None,
                    });
            entry.label = label.into();
            entry.state = RowState::Active;
            entry.detail = detail;
            entry.progress = Some(progress.clone());
            drop(guard);
            self.update_live();
        }
    }

    pub fn println(&self, line: &str) {
        if let Some(live) = &self.live {
            live.println(line);
        } else {
            println!("{line}");
        }
    }

    /// Print a warning above the live steps, or to stderr when there are none, so it never
    /// mixes into machine-readable stdout.
    pub fn warn(&self, line: &str) {
        if let Some(live) = &self.live {
            live.println(line);
        } else {
            eprintln!("{line}");
        }
    }

    pub fn sync_deployment_resources(
        &self,
        resources: &std::collections::HashMap<String, StackResourceState>,
        deployment_status: DeploymentStatus,
    ) {
        if let Some(state) = &self.state {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());

            let mut entries: Vec<_> = resources.iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));

            for (resource_name, resource) in entries {
                let key = format!("deployment:{resource_name}");
                let label = deployment_resource_label(resource_name, resource);
                let previous_runtime_failure = deployment_status == DeploymentStatus::InitialSetup
                    && resource.lifecycle == Some(ResourceLifecycle::Live)
                    && matches!(
                        resource.status,
                        ResourceStatus::ProvisionFailed
                            | ResourceStatus::UpdateFailed
                            | ResourceStatus::RefreshFailed
                    );
                let detail = if previous_runtime_failure {
                    Some(match deployment_resource_detail(resource) {
                        Some(error) => {
                            format!("Previous failure; runtime retry waits for setup: {error}")
                        }
                        None => "Runtime retry waits for setup".to_string(),
                    })
                } else {
                    deployment_resource_detail(resource)
                };
                let row_state = if previous_runtime_failure {
                    RowState::Pending
                } else {
                    match resource.status {
                        ResourceStatus::Running | ResourceStatus::Deleted => RowState::Complete,
                        ResourceStatus::ProvisionFailed
                        | ResourceStatus::UpdateFailed
                        | ResourceStatus::DeleteFailed
                        | ResourceStatus::RefreshFailed => RowState::Failed,
                        ResourceStatus::Pending
                        | ResourceStatus::Provisioning
                        | ResourceStatus::Updating
                        | ResourceStatus::Deleting
                        | ResourceStatus::TeardownRequired => RowState::Active,
                    }
                };

                let entry = guard
                    .resources
                    .entry(key)
                    .or_insert_with(|| FixedStepsResource {
                        label: String::new(),
                        state: RowState::Pending,
                        detail: None,
                        progress: None,
                    });
                entry.label = label;
                entry.state = row_state;
                entry.detail = Some(
                    detail.unwrap_or_else(|| format_resource_status(resource.status).to_string()),
                );
                entry.progress = None;
            }

            drop(guard);
            self.update_live();
        }
    }
}

// ---------------------------------------------------------------------------
// DevCardScreen — card-based deployment display
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DevResourceEntry {
    pub name: String,
    pub url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DevDeploymentCard {
    pub name: String,
    pub status: DeploymentStatus,
    pub platform: Option<Platform>,
    pub resources: Vec<DevResourceEntry>,
    pub error: Option<String>,
}

pub struct DevCardScreen {
    live: Option<Arc<LiveRegion>>,
}

impl DevCardScreen {
    pub fn new(parent: Option<Arc<LiveRegion>>) -> Self {
        let live = match parent {
            Some(lr) => Some(lr),
            None if supports_ansi() => Some(Arc::new(LiveRegion::new())),
            None => None,
        };

        Self { live }
    }

    pub fn is_enabled(&self) -> bool {
        self.live.is_some()
    }

    pub fn update(&self, cards: &[DevDeploymentCard]) {
        let Some(live) = &self.live else {
            return;
        };

        let cards_text = render_deployment_cards(cards);
        let footer_text = render_dev_actions_footer();
        let mut lines: Vec<String> = Vec::new();
        for line in cards_text.lines() {
            lines.push(line.to_string());
        }
        for line in footer_text.lines() {
            lines.push(line.to_string());
        }
        live.set_section("cards", lines);
    }

    pub fn println(&self, line: &str) {
        if let Some(live) = &self.live {
            live.println(line);
        } else {
            println!("{line}");
        }
    }
}

// No Drop impl — LiveRegion leaves the last rendered content visible on drop.
// Clearing the section here would wipe the cards before the user sees them.

// ---------------------------------------------------------------------------
// Status formatting
// ---------------------------------------------------------------------------

pub fn format_resource_status(status: ResourceStatus) -> &'static str {
    match status {
        ResourceStatus::Pending => "Queued",
        ResourceStatus::Provisioning => "Provisioning",
        ResourceStatus::ProvisionFailed => "Failed",
        ResourceStatus::Running => "Ready",
        ResourceStatus::Updating => "Updating",
        ResourceStatus::UpdateFailed => "Failed",
        ResourceStatus::Deleting => "Deleting",
        ResourceStatus::DeleteFailed => "Failed",
        ResourceStatus::Deleted => "Deleted",
        ResourceStatus::TeardownRequired => "Teardown Required",
        ResourceStatus::RefreshFailed => "Failed",
    }
}

pub fn format_deployment_status(status: DeploymentStatus) -> &'static str {
    match status {
        DeploymentStatus::Pending => "Queued",
        DeploymentStatus::PreflightsFailed => "Failed",
        DeploymentStatus::InitialSetup => "Initializing",
        DeploymentStatus::InitialSetupFailed => "Failed",
        DeploymentStatus::Provisioning => "Provisioning",
        DeploymentStatus::WaitingForMachines => "Waiting for machines",
        DeploymentStatus::WaitingForSecrets => "Waiting for secrets",
        DeploymentStatus::ProvisioningFailed => "Failed",
        DeploymentStatus::Running => "Running",
        DeploymentStatus::RefreshFailed => "Failed",
        DeploymentStatus::UpdatePending => "Queued",
        DeploymentStatus::Updating => "Updating",
        DeploymentStatus::UpdateFailed => "Failed",
        DeploymentStatus::DeletePending => "Queued",
        DeploymentStatus::Deleting => "Deleting",
        DeploymentStatus::DeleteFailed => "Failed",
        DeploymentStatus::RetentionRequired => "Access Cleanup Required",
        DeploymentStatus::Retained => "Data Retained",
        DeploymentStatus::TeardownRequired => "Teardown Required",
        DeploymentStatus::TeardownFailed => "Teardown Failed",
        DeploymentStatus::Deleted => "Deleted",
        DeploymentStatus::Error => "Error",
    }
}

pub fn deployment_resource_detail(resource: &StackResourceState) -> Option<String> {
    match resource.status {
        ResourceStatus::ProvisionFailed
        | ResourceStatus::UpdateFailed
        | ResourceStatus::DeleteFailed
        | ResourceStatus::RefreshFailed => {
            resource.error.as_ref().map(|error| error.message.clone())
        }
        _ => None,
    }
}

fn deployment_resource_label(resource_name: &str, resource: &StackResourceState) -> String {
    format!("{} ({})", resource_name, resource.resource_type)
}

// ---------------------------------------------------------------------------
// UiCommandKind + EventBus integration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiCommandKind {
    Build,
    Release,
}

pub fn event_bus_for_command(kind: Option<UiCommandKind>, json_output: bool) -> Option<EventBus> {
    let kind = kind?;
    if json_output || !supports_ansi() {
        let handler = Arc::new(LineCommandEventHandler::new());
        return Some(EventBus::with_handlers(vec![handler]));
    }
    let handler = Arc::new(CommandEventHandler::new(kind));
    Some(EventBus::with_handlers(vec![handler]))
}

/// Stable, non-ANSI progress on stderr for JSON output and CI.
struct LineCommandEventHandler {
    compilation_updates: Mutex<HashMap<String, (Instant, String)>>,
}

impl LineCommandEventHandler {
    fn new() -> Self {
        Self {
            compilation_updates: Mutex::new(HashMap::new()),
        }
    }

    fn record_compilation_progress(&self, id: String, progress: String, now: Instant) -> bool {
        let mut updates = self
            .compilation_updates
            .lock()
            .expect("line command event state poisoned");

        match updates.get_mut(&id) {
            Some((last_printed, latest_progress))
                if now.saturating_duration_since(*last_printed) < Duration::from_secs(10) =>
            {
                *latest_progress = progress;
                false
            }
            Some(update) => {
                *update = (now, progress);
                true
            }
            None => {
                updates.insert(id, (now, progress));
                true
            }
        }
    }

    fn print_created(event: &AlienEvent) {
        match event {
            AlienEvent::LoadingConfiguration => eprintln!("Loading configuration"),
            AlienEvent::RunningPreflights {
                stack, platform, ..
            } => {
                eprintln!("Running preflights for {stack} ({platform})")
            }
            AlienEvent::BuildingResource {
                resource_name,
                resource_type,
                related_resources,
            } => eprintln!(
                "Building {}",
                build_resource_noun(resource_name, resource_type, related_resources)
            ),
            AlienEvent::CompilingCode { language, .. } => eprintln!("Compiling {language}"),
            AlienEvent::PushingStack {
                platform,
                destination,
                ..
            } => match destination {
                Some(destination) => eprintln!("Pushing {platform} images to {destination}"),
                None => eprintln!("Pushing {platform} images"),
            },
            AlienEvent::PushingResource {
                resource_name,
                resource_type,
            } => eprintln!("Pushing {resource_type} {resource_name}"),
            AlienEvent::CreatingRelease { project } => eprintln!("Creating release for {project}"),
            _ => {}
        }
    }
}

#[async_trait]
impl EventHandler for LineCommandEventHandler {
    async fn on_event_change(&self, change: EventChange) -> alien_core::Result<()> {
        match change {
            EventChange::Created { event, .. } => Self::print_created(&event),
            EventChange::Updated { id, event, .. } => {
                if let AlienEvent::RunningPreflights {
                    platform, warnings, ..
                } = &event
                {
                    for warning in warnings {
                        eprintln!("Warning ({platform}): {warning}");
                    }
                }
                if let AlienEvent::CompilingCode {
                    progress: Some(progress),
                    ..
                } = event
                {
                    let now = Instant::now();
                    if self.record_compilation_progress(id, progress.clone(), now) {
                        eprintln!("  {progress}");
                    }
                }
            }
            EventChange::StateChanged { id, new_state, .. } => {
                let last_progress = self
                    .compilation_updates
                    .lock()
                    .expect("line command event state poisoned")
                    .remove(&id)
                    .map(|(_, progress)| progress);
                match new_state {
                    EventState::Success => {
                        if let Some(progress) = last_progress {
                            eprintln!("  {progress}");
                        }
                    }
                    EventState::Failed { error } => {
                        if let Some(error) = error {
                            eprintln!("Failed: {}", error.message);
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// CommandEventHandler — event-driven progress for build/release
// ---------------------------------------------------------------------------

struct CommandEventHandler {
    kind: UiCommandKind,
    live: LiveRegion,
    state: Mutex<CommandEventState>,
}

struct CommandEventState {
    status_message: Option<String>,
    event_roles: HashMap<String, EventRole>,
    resources: IndexMap<String, CommandResource>,
}

#[derive(Clone)]
enum EventRole {
    Status,
    PlatformScope {
        platform: String,
        destination: Option<String>,
    },
    ResourceScope(String),
    ResourceChild(String),
}

struct CommandResource {
    label: String,
    state: RowState,
    detail: Option<String>,
    progress: Option<PushProgress>,
}

impl CommandEventHandler {
    fn new(kind: UiCommandKind) -> Self {
        Self {
            kind,
            live: LiveRegion::new(),
            state: Mutex::new(CommandEventState {
                status_message: None,
                event_roles: HashMap::new(),
                resources: IndexMap::new(),
            }),
        }
    }

    fn rebuild_lines(state: &CommandEventState, max_line_width: Option<usize>) -> Vec<String> {
        let mut lines = Vec::new();

        if let Some(msg) = &state.status_message {
            let msg = match max_line_width {
                Some(max_line_width) => truncate_to_width(msg, max_line_width.saturating_sub(2)),
                None => msg.clone(),
            };
            lines.push(format!("{SPINNER_PLACEHOLDER} {msg}"));
        }

        let progress_message_width = state
            .resources
            .values()
            .filter(|resource| resource.progress.is_some())
            .map(|resource| {
                measure_text_width(&format_message(&resource.label, resource.detail.as_deref()))
            })
            .max()
            .unwrap_or(0);

        for resource in state.resources.values() {
            if let Some(progress) = &resource.progress {
                lines.push(build_resource_progress_line(
                    &resource.label,
                    resource.detail.as_deref(),
                    progress,
                    progress_message_width,
                    max_line_width,
                ));
            } else {
                lines.push(build_row_line(
                    resource.state,
                    &resource.label,
                    resource.detail.as_deref(),
                ));
            }
        }

        lines
    }

    fn set_status(&self, state: &mut CommandEventState, message: impl Into<String>) {
        state.status_message = Some(message.into());
    }

    fn clear_status(&self, state: &mut CommandEventState) {
        state.status_message = None;
    }

    fn handle_build_created(
        &self,
        state: &mut CommandEventState,
        id: &str,
        parent_id: Option<&str>,
        event: &AlienEvent,
    ) {
        match event {
            AlienEvent::LoadingConfiguration => {
                self.set_status(state, "Loading configuration");
                state.event_roles.insert(id.to_string(), EventRole::Status);
            }
            AlienEvent::RunningPreflights {
                stack, platform, ..
            } => {
                self.set_status(
                    state,
                    format!("Running preflights for {stack} ({platform})"),
                );
                state.event_roles.insert(id.to_string(), EventRole::Status);
            }
            AlienEvent::BuildingResource {
                resource_name,
                resource_type,
                related_resources,
            } => {
                self.clear_status(state);
                let key = format!("build:{resource_type}:{resource_name}");
                let label = build_resource_noun(resource_name, resource_type, related_resources);
                let entry = state
                    .resources
                    .entry(key.clone())
                    .or_insert_with(|| CommandResource {
                        label: label.clone(),
                        state: RowState::Active,
                        detail: None,
                        progress: None,
                    });
                entry.label = label;
                entry.state = RowState::Active;
                entry.detail = None;
                state
                    .event_roles
                    .insert(id.to_string(), EventRole::ResourceScope(key));
            }
            AlienEvent::PushingStack {
                platform,
                destination,
                ..
            } => {
                self.handle_pushing_stack(state, id, platform, destination);
            }
            AlienEvent::CompilingCode { language, progress } => {
                if let Some(resource_key) =
                    parent_id.and_then(|parent| resource_key_from_parent_or_child(state, parent))
                {
                    state.event_roles.insert(
                        id.to_string(),
                        EventRole::ResourceChild(resource_key.clone()),
                    );
                    if let Some(entry) = state.resources.get_mut(&resource_key) {
                        entry.detail = progress
                            .clone()
                            .or_else(|| Some(format!("compiling {language}")));
                    }
                }
            }
            AlienEvent::Finished => {
                self.clear_status(state);
            }
            _ => {}
        }
    }

    fn handle_release_created(
        &self,
        state: &mut CommandEventState,
        id: &str,
        parent_id: Option<&str>,
        event: &AlienEvent,
    ) {
        match event {
            AlienEvent::LoadingConfiguration => {
                self.set_status(state, "Loading configuration");
                state.event_roles.insert(id.to_string(), EventRole::Status);
            }
            AlienEvent::RunningPreflights {
                stack, platform, ..
            } => {
                self.set_status(
                    state,
                    format!("Running preflights for {stack} ({platform})"),
                );
                state.event_roles.insert(id.to_string(), EventRole::Status);
            }
            AlienEvent::BuildingResource {
                resource_name,
                resource_type,
                related_resources,
            } => {
                self.clear_status(state);
                let key = format!("release-build:{resource_type}:{resource_name}");
                let label = build_resource_noun(resource_name, resource_type, related_resources);
                let entry = state
                    .resources
                    .entry(key.clone())
                    .or_insert_with(|| CommandResource {
                        label: label.clone(),
                        state: RowState::Active,
                        detail: None,
                        progress: None,
                    });
                entry.label = label;
                entry.state = RowState::Active;
                entry.detail = None;
                state
                    .event_roles
                    .insert(id.to_string(), EventRole::ResourceScope(key));
            }
            AlienEvent::CompilingCode { language, progress } => {
                if let Some(resource_key) =
                    parent_id.and_then(|parent| resource_key_from_parent_or_child(state, parent))
                {
                    state.event_roles.insert(
                        id.to_string(),
                        EventRole::ResourceChild(resource_key.clone()),
                    );
                    if let Some(entry) = state.resources.get_mut(&resource_key) {
                        entry.detail = progress
                            .clone()
                            .or_else(|| Some(format!("compiling {language}")));
                    }
                }
            }
            AlienEvent::PushingStack {
                platform,
                destination,
                ..
            } => {
                self.handle_pushing_stack(state, id, platform, destination);
            }
            AlienEvent::PushingResource {
                resource_name,
                resource_type,
            } => {
                self.clear_status(state);
                let (platform, destination) = parent_id
                    .and_then(|parent| platform_scope_from_parent(state, parent))
                    .unwrap_or((None, None));
                let key = match platform.as_deref() {
                    Some(platform) => format!("push:{platform}:{resource_type}:{resource_name}"),
                    None => format!("push:{resource_type}:{resource_name}"),
                };
                let label = format!("{resource_type} {resource_name}");
                let entry = state
                    .resources
                    .entry(key.clone())
                    .or_insert_with(|| CommandResource {
                        label: label.clone(),
                        state: RowState::Active,
                        detail: None,
                        progress: None,
                    });
                entry.label = label;
                entry.state = RowState::Active;
                entry.detail = destination
                    .as_ref()
                    .map(|destination| format!("to {destination}"))
                    .or_else(|| Some("preparing".to_string()));
                state
                    .event_roles
                    .insert(id.to_string(), EventRole::ResourceScope(key));
            }
            AlienEvent::PushingImage { image, progress } => {
                if let Some(resource_key) =
                    parent_id.and_then(|parent| resource_key_from_parent_or_child(state, parent))
                {
                    state.event_roles.insert(
                        id.to_string(),
                        EventRole::ResourceChild(resource_key.clone()),
                    );
                    if let Some(entry) = state.resources.get_mut(&resource_key) {
                        entry.detail = progress
                            .as_ref()
                            .map(|p| p.operation.clone())
                            .or_else(|| Some(format!("pushing {image}")));
                        entry.progress = progress.clone();
                    }
                }
            }
            AlienEvent::CreatingRelease { project } => {
                self.set_status(state, format!("Creating release for {project}"));
                state.event_roles.insert(id.to_string(), EventRole::Status);
            }
            AlienEvent::Finished => {
                self.clear_status(state);
            }
            _ => {}
        }
    }
}

#[async_trait]
impl EventHandler for CommandEventHandler {
    async fn on_event_change(&self, change: EventChange) -> alien_core::Result<()> {
        match change {
            EventChange::Created {
                id,
                parent_id,
                event,
                ..
            } => {
                let mut state = self.state.lock().expect("command event state poisoned");
                match self.kind {
                    UiCommandKind::Build => {
                        self.handle_build_created(&mut state, &id, parent_id.as_deref(), &event)
                    }
                    UiCommandKind::Release => {
                        self.handle_release_created(&mut state, &id, parent_id.as_deref(), &event)
                    }
                }
                self.live.set_section(
                    "events",
                    Self::rebuild_lines(&state, Some(self.live.line_width())),
                );
            }
            EventChange::Updated { id, event, .. } => {
                if let AlienEvent::RunningPreflights {
                    platform, warnings, ..
                } = &event
                {
                    for warning in warnings {
                        self.live
                            .println(&format!("Warning ({platform}): {warning}"));
                    }
                }
                let mut state = self.state.lock().expect("command event state poisoned");
                let resource_key = match state.event_roles.get(&id).cloned() {
                    Some(EventRole::ResourceChild(resource_key)) => Some(resource_key),
                    _ => None,
                };
                if let Some(resource_key) = resource_key {
                    match event {
                        AlienEvent::CompilingCode { language, progress } => {
                            if let Some(entry) = state.resources.get_mut(&resource_key) {
                                entry.detail = progress
                                    .clone()
                                    .or_else(|| Some(format!("compiling {language}")));
                                entry.progress = None;
                            }
                        }
                        AlienEvent::PushingImage { progress, image } => {
                            if let Some(entry) = state.resources.get_mut(&resource_key) {
                                entry.detail = progress
                                    .as_ref()
                                    .map(|p| p.operation.clone())
                                    .or_else(|| Some(format!("pushing {image}")));
                                entry.progress = progress.clone();
                            }
                        }
                        _ => {}
                    }
                }
                self.live.set_section(
                    "events",
                    Self::rebuild_lines(&state, Some(self.live.line_width())),
                );
            }
            EventChange::StateChanged { id, new_state, .. } => {
                let mut state = self.state.lock().expect("command event state poisoned");
                match state.event_roles.get(&id).cloned() {
                    Some(EventRole::Status) | Some(EventRole::PlatformScope { .. }) => {
                        match new_state {
                            EventState::Success | EventState::Failed { .. } => {
                                self.clear_status(&mut state);
                            }
                            _ => {}
                        }
                    }
                    Some(EventRole::ResourceScope(resource_key)) => match new_state {
                        EventState::Success => {
                            if let Some(entry) = state.resources.get_mut(&resource_key) {
                                entry.state = RowState::Complete;
                                entry.detail = None;
                                entry.progress = None;
                            }
                        }
                        EventState::Failed { error } => {
                            if let Some(entry) = state.resources.get_mut(&resource_key) {
                                entry.state = RowState::Failed;
                                entry.detail = error.as_ref().map(|e| e.message.clone());
                                entry.progress = None;
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                };
                self.live.set_section(
                    "events",
                    Self::rebuild_lines(&state, Some(self.live.line_width())),
                );
            }
        }

        Ok(())
    }
}

impl CommandEventHandler {
    fn handle_pushing_stack(
        &self,
        state: &mut CommandEventState,
        id: &str,
        platform: &str,
        destination: &Option<String>,
    ) {
        state
            .resources
            .retain(|key, _| !key.starts_with("release-build:"));
        self.set_status(
            state,
            match destination {
                Some(destination) => {
                    format!("Pushing {platform} images to {destination}")
                }
                None => format!("Pushing {platform} images"),
            },
        );
        state.event_roles.insert(
            id.to_string(),
            EventRole::PlatformScope {
                platform: platform.to_string(),
                destination: destination.clone(),
            },
        );
    }
}

fn resource_key_from_parent_or_child(state: &CommandEventState, parent_id: &str) -> Option<String> {
    match state.event_roles.get(parent_id) {
        Some(EventRole::ResourceScope(resource_key))
        | Some(EventRole::ResourceChild(resource_key)) => Some(resource_key.clone()),
        _ => None,
    }
}

fn platform_scope_from_parent(
    state: &CommandEventState,
    parent_id: &str,
) -> Option<(Option<String>, Option<String>)> {
    match state.event_roles.get(parent_id) {
        Some(EventRole::PlatformScope {
            platform,
            destination,
        }) => Some((Some(platform.clone()), destination.clone())),
        _ => None,
    }
}

fn build_resource_noun(
    resource_name: &str,
    resource_type: &str,
    related_resources: &[String],
) -> String {
    if !related_resources.is_empty() && related_resources.len() > 1 {
        format!("{resource_type} {} (shared)", related_resources.join(", "))
    } else {
        format!("{resource_type} {resource_name}")
    }
}

#[cfg(test)]
mod command_event_tests {
    use super::*;

    #[test]
    fn setup_progress_distinguishes_saved_runtime_failures() {
        let state = Arc::new(Mutex::new(FixedStepsState {
            step_labels: vec![],
            step_states: vec![],
            step_details: vec![],
            resources: IndexMap::new(),
        }));
        let steps = FixedSteps {
            live: None,
            state: Some(state.clone()),
        };
        let mut resource = StackResourceState::new_pending(
            "storage".to_string(),
            alien_core::Resource::new(alien_core::Storage::new("data".to_string()).build()),
            Some(ResourceLifecycle::Live),
            vec![],
        );
        resource.error = Some(AlienError::new(GenericError {
            message: "startup credentials unavailable".to_string(),
        }));
        for failed_status in [
            ResourceStatus::ProvisionFailed,
            ResourceStatus::UpdateFailed,
            ResourceStatus::RefreshFailed,
        ] {
            resource.status = failed_status;
            for lifecycle in [
                Some(ResourceLifecycle::Live),
                Some(ResourceLifecycle::Frozen),
                None,
            ] {
                resource.lifecycle = lifecycle;
                let resources = HashMap::from([("data".to_string(), resource.clone())]);
                steps.sync_deployment_resources(&resources, DeploymentStatus::InitialSetup);
                {
                    let guard = state.lock().unwrap();
                    let row = &guard.resources["deployment:data"];
                    assert_eq!(
                        row.state,
                        if lifecycle == Some(ResourceLifecycle::Live) {
                            RowState::Pending
                        } else {
                            RowState::Failed
                        }
                    );
                    let rendered = guard.build_lines().join("\n");
                    assert!(rendered.contains("startup credentials unavailable"));
                    assert_eq!(
                        rendered.contains("runtime retry waits for setup"),
                        lifecycle == Some(ResourceLifecycle::Live)
                    );
                }
                steps.sync_deployment_resources(&resources, DeploymentStatus::Provisioning);
                let guard = state.lock().unwrap();
                assert_eq!(guard.resources["deployment:data"].state, RowState::Failed);
                assert!(!guard
                    .build_lines()
                    .join("\n")
                    .contains("runtime retry waits for setup"));
            }
        }
        resource.lifecycle = Some(ResourceLifecycle::Live);
        resource.status = ResourceStatus::DeleteFailed;
        steps.sync_deployment_resources(
            &HashMap::from([("data".to_string(), resource)]),
            DeploymentStatus::InitialSetup,
        );
        assert_eq!(
            state.lock().unwrap().resources["deployment:data"].state,
            RowState::Failed
        );
    }

    // Capture the real handlers in isolated processes: eprintln! and console::Term
    // use different stderr paths, and a tracing subscriber must not mask a regression.
    #[test]
    fn completed_preflight_warnings_reach_stderr_with_tracing_off() {
        for handler in ["line", "terminal"] {
            for warnings in ["present", "empty"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "ui::command_event_tests::preflight_warning_output_child",
                        "--ignored",
                        "--nocapture",
                        "--quiet",
                    ])
                    .env("ALIEN_LOG", "off")
                    .env("RUST_LOG", "off")
                    .env("ALIEN_TEST_WARNING_HANDLER", handler)
                    .env("ALIEN_TEST_WARNING_LIST", warnings)
                    .output()
                    .expect("warning output subprocess should run");
                assert!(output.status.success(), "{handler}/{warnings}: {output:?}");

                let stderr = String::from_utf8(output.stderr).unwrap();
                let expected = if warnings == "present" {
                    "Warning (aws): quota observation unavailable\n"
                } else {
                    ""
                };
                assert_eq!(stderr, expected, "{handler}/{warnings}");

                // libtest writes its opening banner before invoking the child.
                // The child exits after writing the same JSON-shaped command result
                // to stdout, so any handler output there makes this parse fail.
                let stdout = String::from_utf8(output.stdout).unwrap();
                let json = stdout
                    .strip_prefix("\nrunning 1 test\n")
                    .expect("only the libtest banner may precede the command result");
                let result: serde_json::Value = serde_json::from_str(json)
                    .expect("warning handlers must leave JSON stdout parseable");
                assert_eq!(result, serde_json::json!({"success": true}));
            }
        }
    }

    #[tokio::test]
    #[ignore = "invoked in a subprocess to capture actual stdout/stderr"]
    async fn preflight_warning_output_child() {
        let handler = std::env::var("ALIEN_TEST_WARNING_HANDLER").unwrap();
        let warnings = if std::env::var("ALIEN_TEST_WARNING_LIST").unwrap() == "present" {
            vec!["quota observation unavailable".to_string()]
        } else {
            Vec::new()
        };
        assert!(!tracing::enabled!(tracing::Level::WARN));
        let change = EventChange::Updated {
            id: "preflights".to_string(),
            updated_at: chrono::Utc::now(),
            event: AlienEvent::RunningPreflights {
                stack: "example".to_string(),
                platform: "aws".to_string(),
                warnings,
            },
        };
        if handler == "line" {
            LineCommandEventHandler::new()
                .on_event_change(change)
                .await
                .unwrap();
        } else {
            let handler = CommandEventHandler::new(UiCommandKind::Build);
            handler.on_event_change(change).await.unwrap();
            drop(handler);
        }
        println!("{{\"success\":true}}");
        // Avoid libtest's success footer contaminating the captured command result.
        std::process::exit(0);
    }

    fn empty_command_state() -> CommandEventState {
        CommandEventState {
            status_message: None,
            event_roles: HashMap::new(),
            resources: IndexMap::new(),
        }
    }

    #[test]
    fn line_progress_throttles_from_the_last_printed_update() {
        let handler = LineCommandEventHandler::new();
        let started = Instant::now();

        assert!(handler.record_compilation_progress(
            "compile".to_string(),
            "first".to_string(),
            started,
        ));
        assert!(!handler.record_compilation_progress(
            "compile".to_string(),
            "suppressed".to_string(),
            started + Duration::from_secs(1),
        ));
        assert!(handler.record_compilation_progress(
            "compile".to_string(),
            "periodic".to_string(),
            started + Duration::from_secs(10),
        ));
    }

    #[test]
    fn release_pushing_stack_clears_build_rows() {
        let handler = CommandEventHandler::new(UiCommandKind::Release);
        let mut state = empty_command_state();

        handler.handle_release_created(
            &mut state,
            "build-shared",
            None,
            &AlienEvent::BuildingResource {
                resource_name: "control-api".to_string(),
                resource_type: "container".to_string(),
                related_resources: vec![
                    "control-api".to_string(),
                    "messaging-gateway".to_string(),
                    "agent-core".to_string(),
                ],
            },
        );

        assert!(state
            .resources
            .contains_key("release-build:container:control-api"));

        handler.handle_release_created(
            &mut state,
            "push-stack",
            None,
            &AlienEvent::PushingStack {
                stack: "customer-data-plane".to_string(),
                platform: "kubernetes".to_string(),
                destination: Some("managed registry".to_string()),
            },
        );

        assert!(state
            .resources
            .keys()
            .all(|key| !key.starts_with("release-build:")));
        assert_eq!(
            state.status_message.as_deref(),
            Some("Pushing kubernetes images to managed registry")
        );

        handler.handle_release_created(
            &mut state,
            "push-shared",
            Some("push-stack"),
            &AlienEvent::PushingResource {
                resource_name: "control-api, messaging-gateway, agent-core (shared)".to_string(),
                resource_type: "container".to_string(),
            },
        );

        assert!(state.resources.contains_key(
            "push:kubernetes:container:control-api, messaging-gateway, agent-core (shared)"
        ));
    }

    #[test]
    fn progress_line_fits_narrow_terminal_width() {
        let progress = PushProgress {
            operation: "uploading".to_string(),
            layers_uploaded: 0,
            total_layers: 0,
            bytes_uploaded: 94_800_000,
            total_bytes: 289_400_000,
        };

        let line = build_resource_progress_line(
            "container control-api, messaging-gateway, agent-core, task-scheduler, billing-worker (shared)",
            None,
            &progress,
            95,
            Some(80),
        )
        .replace(SPINNER_PLACEHOLDER, "⠋");

        assert!(
            measure_text_width(&line) <= 80,
            "line should fit in 80 columns: {line}"
        );
        assert!(line.contains("..."));
        assert!(line.contains("["));
        assert!(line.contains('/'));
    }
}

// ---------------------------------------------------------------------------
// Card rendering (pure string formatting — unchanged)
// ---------------------------------------------------------------------------

pub fn render_deployment_cards(cards: &[DevDeploymentCard]) -> String {
    let mut sorted = cards.to_vec();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));

    let rendered: Vec<String> = sorted.iter().map(render_single_card).collect();
    // Leading blank line separates cards from the steps above
    format!("\n{}", rendered.join("\n"))
}

pub fn render_single_card(card: &DevDeploymentCard) -> String {
    let (status_icon, status_label): (&str, &str) = match card.status {
        DeploymentStatus::Running => ("●", "running"),
        DeploymentStatus::Pending => ("◐", "pending"),
        DeploymentStatus::PreflightsFailed => ("✗", "preflights failed"),
        DeploymentStatus::InitialSetup => ("◐", "initial setup"),
        DeploymentStatus::Provisioning => ("◐", "provisioning"),
        DeploymentStatus::WaitingForMachines => ("◐", "waiting for machines"),
        DeploymentStatus::WaitingForSecrets => ("◐", "waiting for secrets"),
        DeploymentStatus::UpdatePending | DeploymentStatus::Updating => ("◐", "updating"),
        DeploymentStatus::DeletePending | DeploymentStatus::Deleting => ("◐", "stopping"),
        DeploymentStatus::RetentionRequired => ("◐", "access cleanup required"),
        DeploymentStatus::Retained => ("✓", "data retained"),
        DeploymentStatus::TeardownRequired => ("◐", "teardown required"),
        DeploymentStatus::TeardownFailed => ("✗", "teardown failed"),
        _ => ("✗", "failed"),
    };

    // Build plain-text content lines (no ANSI) to measure widths accurately
    let name_col_width = card
        .resources
        .iter()
        .map(|r| r.name.len())
        .max()
        .unwrap_or(0)
        .max(4);

    let mut content_lines: Vec<String> = Vec::new();
    for resource in &card.resources {
        let value = resource.url.as_deref().unwrap_or("running");
        content_lines.push(format!(
            "  {:<width$}  {}",
            resource.name,
            value,
            width = name_col_width
        ));
    }

    if let Some(error) = &card.error {
        if !card.resources.is_empty() {
            content_lines.push(String::new());
        }
        content_lines.push(format!("  Error: {error}"));
    }

    // Platform label for the header (e.g. "AWS", "Local")
    let platform_label = card.platform.as_ref().map(|p| match p {
        Platform::Aws => "AWS",
        Platform::Gcp => "GCP",
        Platform::Azure => "Azure",
        Platform::Kubernetes => "K8s",
        Platform::Machines => "Machines",
        Platform::Local => "Local",
        Platform::Test => "Test",
    });

    // Calculate inner width from all elements (all plain text, no ANSI).
    // Use measure_text_width() for correct Unicode display width.
    // Add 2 columns of right padding so content doesn't touch the border.
    let platform_plain = platform_label
        .map(|p| format!(" · {p}"))
        .unwrap_or_default();
    let header_plain = format!(
        "─ {}{} ── {} {} ─",
        card.name, platform_plain, status_icon, status_label
    );
    let max_content_width = content_lines
        .iter()
        .map(|l| measure_text_width(l) + 2)
        .max()
        .unwrap_or(0);
    let inner_width = max_content_width
        .max(measure_text_width(&header_plain))
        .max(30);

    // Top border: ╭─ name · AWS ──────── ● running ─╮
    let status_styled = match card.status {
        DeploymentStatus::Running => style(format!("{status_icon} {status_label}"))
            .green()
            .to_string(),
        DeploymentStatus::Pending
        | DeploymentStatus::InitialSetup
        | DeploymentStatus::Provisioning
        | DeploymentStatus::WaitingForMachines
        | DeploymentStatus::WaitingForSecrets => style(format!("{status_icon} {status_label}"))
            .cyan()
            .to_string(),
        DeploymentStatus::UpdatePending
        | DeploymentStatus::Updating
        | DeploymentStatus::DeletePending
        | DeploymentStatus::Deleting
        | DeploymentStatus::TeardownRequired => style(format!("{status_icon} {status_label}"))
            .yellow()
            .to_string(),
        _ => style(format!("{status_icon} {status_label}"))
            .red()
            .to_string(),
    };

    let platform_styled = platform_label
        .map(|p| format!(" · {}", style(p).dim()))
        .unwrap_or_default();
    let name_section_plain = format!("─ {}{} ", card.name, platform_plain);
    let name_section_styled = format!("─ {}{} ", card.name, platform_styled);
    let status_section_plain = format!(" {} {} ─", status_icon, status_label);
    let fill_len = inner_width
        .saturating_sub(measure_text_width(&name_section_plain))
        .saturating_sub(measure_text_width(&status_section_plain));
    let fill = "─".repeat(fill_len);
    let top = format!("╭{name_section_styled}{fill} {status_styled} ─╮");

    // Content rows: │  resource  url                    │
    let body: Vec<String> = content_lines
        .iter()
        .map(|line| {
            let pad = inner_width.saturating_sub(measure_text_width(line));
            format!("│{line}{:pad$}│", "")
        })
        .collect();

    // Bottom border: ╰──────────────────────────────────╯
    let bottom = format!("╰{}╯", "─".repeat(inner_width));

    let mut parts = vec![top];
    parts.extend(body);
    parts.push(bottom);
    parts.join("\n")
}

fn render_dev_actions_footer() -> String {
    format!(
        "\n{}  {}  {}",
        format!(
            "{} {} {}",
            command("alien dev release"),
            dim_label("→"),
            dim_label("push changes")
        ),
        format!(
            "{} {} {}",
            command("alien dev deploy"),
            dim_label("→"),
            dim_label("new deployment")
        ),
        format!(
            "{} {} {}",
            dim_label("Ctrl+C"),
            dim_label("→"),
            dim_label("stop")
        ),
    )
}

pub fn render_serve_actions_footer() -> String {
    format!(
        "\n{}  {}  {}",
        format!(
            "{} {} {}",
            command("alien release"),
            dim_label("→"),
            dim_label("push changes")
        ),
        format!(
            "{} {} {}",
            command("alien onboard <name>"),
            dim_label("→"),
            dim_label("new customer")
        ),
        format!(
            "{} {} {}",
            dim_label("Ctrl+C"),
            dim_label("→"),
            dim_label("stop")
        ),
    )
}

// ---------------------------------------------------------------------------
// Standalone spinner (for init.rs and similar simple cases)
// ---------------------------------------------------------------------------

pub struct Spinner {
    live: Option<LiveRegion>,
}

impl Spinner {
    pub fn new(message: &str) -> Self {
        if !supports_ansi() {
            eprint!("{message}... ");
            return Self { live: None };
        }

        let live = LiveRegion::new();
        live.set_section("spinner", vec![format!("{SPINNER_PLACEHOLDER} {message}")]);
        Self { live: Some(live) }
    }

    pub fn finish_and_clear(self) {
        if let Some(live) = &self.live {
            live.clear();
        } else {
            eprintln!();
        }
        // Drop happens here — LiveRegion stop + join, nothing left on screen
    }
}
