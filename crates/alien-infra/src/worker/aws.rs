#[cfg(test)]
mod storage_notifications_tests;

mod linked_containers;

use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};
use tracing::{debug, info, warn};

use crate::core::linked_bindings;
use crate::core::verifier;
use crate::core::EnvironmentVariableBuilder;

use crate::core::aws_tag_scoped::{
    certificates_imported_with_token, delete_imported_certificate, delete_tag_scoped,
    is_remote_access_denied, is_remote_not_found, remote_rejection_message, with_import_token,
    TagScopedDelete, CREATE_ATTEMPT_TAG,
};
use crate::core::split_certificate_chain;
use crate::core::ResourceController;
use crate::core::ResourceControllerContext;
use crate::error::{ErrorData, Result};
use crate::worker::certificate_wait::{CERTIFICATE_WAIT_MAX_POLLS, CERTIFICATE_WAIT_POLL_SECS};
use crate::worker::ecr_region::ImageInRegion;
use crate::worker::readiness_probe::{
    run_readiness_probe_with_dns_override, ReadinessProbeDnsOverride, READINESS_PROBE_MAX_ATTEMPTS,
};
use alien_aws_clients::apigateway::{
    CreateBasePathMappingRequest, CreateDeploymentRequest,
    CreateDomainNameRequest as CreateRestDomainNameRequest, CreateResourceRequest,
    CreateRestApiRequest, EndpointConfiguration as RestEndpointConfiguration,
    PutIntegrationRequest, PutMethodRequest,
};
use alien_aws_clients::apigatewayv2::{
    CreateApiMappingRequest, CreateApiRequest, CreateDomainNameRequest, CreateIntegrationRequest,
    CreateRouteRequest, CreateStageRequest, DomainNameConfiguration,
};
use alien_aws_clients::cloudwatch_logs::{CreateLogGroupRequest, PutRetentionPolicyRequest};
use alien_aws_clients::ec2::{DescribeNetworkInterfacesRequest, Filter};
use alien_aws_clients::eventbridge::{
    EventBridgeApi, EventBridgeTag, EventBridgeTarget, PutRuleRequest, PutTargetsRequest,
};
use alien_aws_clients::lambda::{
    AddPermissionRequest, CreateFunctionRequest, Environment, FunctionCode, FunctionConfiguration,
    ListEventSourceMappingsRequest, UpdateFunctionCodeRequest, UpdateFunctionConfigurationRequest,
    VpcConfig,
};
use alien_aws_clients::s3::{LambdaFunctionConfiguration, NotificationConfiguration};
use alien_client_core::ErrorData as CloudClientErrorData;
use alien_core::{
    standard_resource_tags, AwsLambdaWorkerHeartbeatData, CertificateStatus, DnsRecordStatus,
    HeartbeatBackend, HeartbeatCollectionIssue, HeartbeatCollectionIssueReason,
    HeartbeatIssueSeverity, Network, NetworkSettings, ObservedHealth, Platform,
    ProviderLifecycleState, ResourceDefinition, ResourceHeartbeat, ResourceHeartbeatData,
    ResourceOutputs, ResourceRef, ResourceStatus, Worker, WorkerHeartbeatData, WorkerOutputs,
    WorkloadHeartbeatStatus, AWS_LOG_RETENTION_DAYS,
};
use alien_error::{AlienError, Context, ContextError, IntoAlienError};
use alien_macros::controller;
use alien_permissions::aws_resource_policies::aws_prefixed_resource_name;
use chrono::Utc;
use uuid::Uuid;

/// The verifier write that gives function `name` the reserved concurrency `limit`, or none.
fn concurrency_write(name: &str, limit: Option<u32>) -> verifier::CloudWrite {
    match limit {
        Some(limit) => verifier::CloudWrite::PutFunctionConcurrency {
            function_name: name.to_string(),
            reserved_concurrent_executions: limit,
        },
        None => verifier::CloudWrite::DeleteFunctionConcurrency {
            function_name: name.to_string(),
        },
    }
}

/// A reservation race has the same quota identity as the early account check.
fn lambda_concurrency_error(error: AlienError<CloudClientErrorData>, region: &str) -> AlienError {
    if let Some(CloudClientErrorData::InvalidInput { message, .. }) = &error.error {
        if message.contains("UnreservedConcurrentExecution") {
            let quota = alien_preflights::runtime::aws_lambda::quota_identity(region);
            let message = format!(
                "{} ({}, {}): {}. Request an increase: {}",
                quota.name,
                quota.provider_id,
                quota.scope,
                message.trim_end_matches('.'),
                quota.increase_url
            );
            return error
                .context(ErrorData::CloudQuotaExceeded { quota, message })
                .into_generic();
        }
    }
    error.into_generic()
}

/// Whether a reserved-concurrency change must reach the function before the queue event source
/// mappings are updated. A mapping's MaximumConcurrency may not exceed the function's reserved
/// concurrency, and the mappings are sized from the new limit, so a limit that goes up (or is
/// removed) has to be applied first. A limit that goes down or is newly set is applied after the
/// mappings have been lowered or created.
fn concurrency_precedes_mappings(previous: Option<u32>, desired: Option<u32>) -> bool {
    match (previous, desired) {
        (Some(previous), Some(desired)) => desired > previous,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// The image of a Lambda update: usable now, or still being replicated (the step returns the
/// action to come back later).
enum CheckedImage {
    Ready(String),
    Waiting(AwsWorkerHandlerAction),
}

/// How long a Lambda create or update may stay pending, measured on the wall clock from the
/// first poll. Matches the AWS SDK waiters for Lambda (FunctionActiveV2 and FunctionUpdatedV2
/// poll 300 times at 1 s).
const LAMBDA_WAIT_SECONDS: i64 = 5 * 60;
/// How long a Lambda create or update waits for ECR replication to bring the image into the
/// function's region, counted from the first check that did not find it.
const IMAGE_REPLICATION_WAIT_SECONDS: i64 = 15 * 60;

/// The same wait for a function attached to a VPC. Such a function stays Pending until Lambda
/// has created its Hyperplane ENI, which AWS documents as taking "several minutes", and VPC
/// configuration changes on update take as long. Well above the five minutes a create can
/// take in practice, and still short enough that a stuck create fails within one sitting.
const VPC_LAMBDA_WAIT_SECONDS: i64 = 15 * 60;

/// How long a delete waits for Lambda to release the network interfaces of a function that was
/// attached to a VPC. AWS releases them on its own schedule, measured in tens of minutes, and
/// documents no upper bound. Terraform's `aws_lambda_function` delete waits up to 45 minutes for
/// the same interfaces, so this does too. The wait is counted on the wall clock from the first
/// poll and persists in the controller, so a restart or retry does not shorten it.
const VPC_ENI_WAIT_SECONDS: i64 = 45 * 60;

/// Where a Lambda create or update stands, from one GetFunctionConfiguration read.
#[derive(Debug, PartialEq)]
enum LambdaProgress {
    /// The function is Active and its last create or update succeeded.
    Ready,
    /// Lambda is still working; the text says on what.
    Pending(String),
    /// Lambda reported a failure, or a status the wait cannot finish from; the text says why.
    Failed(String),
}

/// `name=value`, followed by the provider's reason when it gave one.
fn lambda_status(
    name: &str,
    value: Option<&str>,
    code: Option<&str>,
    reason: Option<&str>,
) -> String {
    let value = value.unwrap_or("absent");
    match (code, reason) {
        (Some(code), Some(reason)) => format!("{name}={value} ({code}: {reason})"),
        (Some(detail), None) | (None, Some(detail)) => format!("{name}={value} ({detail})"),
        (None, None) => format!("{name}={value}"),
    }
}

fn lambda_progress(config: &FunctionConfiguration) -> LambdaProgress {
    let state = config.state.as_deref();
    let update = config.last_update_status.as_deref();
    let state_text = lambda_status(
        "State",
        state,
        config.state_reason_code.as_deref(),
        config.state_reason.as_deref(),
    );
    let update_text = lambda_status(
        "LastUpdateStatus",
        update,
        config.last_update_status_reason_code.as_deref(),
        config.last_update_status_reason.as_deref(),
    );
    // A Failed state or update never turns into success on its own: a failed create must be
    // deleted and recreated, and a failed update stays failed until the next update.
    if state == Some("Failed") {
        return LambdaProgress::Failed(state_text);
    }
    if update == Some("Failed") {
        return LambdaProgress::Failed(update_text);
    }
    match (state, update) {
        (Some("Active"), Some("Successful")) => LambdaProgress::Ready,
        (Some("Pending"), _) | (_, Some("InProgress")) => {
            LambdaProgress::Pending(format!("{state_text}, {update_text}"))
        }
        _ => LambdaProgress::Failed(format!(
            "{state_text}, {update_text}; the function is neither ready nor in progress"
        )),
    }
}

/// Generates the full, prefixed AWS resource name.
fn get_aws_worker_name(prefix: &str, name: &str) -> String {
    aws_prefixed_resource_name(prefix, name)
}

// AWS emits both the exact function name and a name followed by a UUID.
// A loose prefix also matches sibling functions such as "worker-v2".
fn lambda_eni_description_matches(description: &str, prefix: &str) -> bool {
    let Some(suffix) = description.strip_prefix(prefix) else {
        return false;
    };
    suffix.is_empty()
        || suffix.strip_prefix('-').is_some_and(|id| {
            id.len() == 36
                && Uuid::parse_str(id)
                    .is_ok_and(|uuid| uuid.hyphenated().to_string().eq_ignore_ascii_case(id))
        })
}

fn readiness_probe_dns_override(
    url: &str,
    fqdn: Option<&str>,
    load_balancer: Option<&LoadBalancerState>,
) -> Option<ReadinessProbeDnsOverride> {
    let fqdn = fqdn?;
    let endpoint = load_balancer?.endpoint.as_ref()?;
    let parsed = reqwest::Url::parse(url).ok()?;
    let url_host = parsed.host_str()?;

    if url_host != fqdn {
        return None;
    }

    Some(ReadinessProbeDnsOverride {
        host: fqdn.to_string(),
        target_dns_name: endpoint.dns_name.clone(),
        port: parsed.port_or_known_default().unwrap_or(443),
    })
}

fn eventbridge_tags(prefix: &str, resource_id: &str) -> Vec<EventBridgeTag> {
    standard_resource_tags(prefix, resource_id)
        .into_iter()
        .map(|(key, value)| EventBridgeTag { key, value })
        .collect()
}

/// Removes a schedule rule's target, then the rule.
///
/// NotFound means the rule is already gone. A denial is logged and skipped, as before: the grant
/// covers only rules carrying the stack's tags, so AWS also denies calls on a rule that is gone.
/// Every other failure is returned, including a target AWS reports it could not remove, because
/// the rule would keep invoking the function.
async fn delete_schedule_rule(
    client: &dyn EventBridgeApi,
    worker_id: &str,
    rule_name: &str,
) -> std::result::Result<(), AlienError<CloudClientErrorData>> {
    match client
        .remove_targets(rule_name, vec!["1".to_string()])
        .await
    {
        Ok(()) => {}
        Err(error) if is_remote_not_found(&error) => {
            info!(worker=%worker_id, rule=%rule_name, "EventBridge rule already gone");
            return Ok(());
        }
        Err(error) if is_remote_access_denied(&error) => {
            warn!(worker=%worker_id, rule=%rule_name, error=%error, "RemoveTargets denied; treating the EventBridge rule as gone");
            return Ok(());
        }
        Err(error) => return Err(error),
    }
    match client.delete_rule(rule_name).await {
        Ok(()) => {
            info!(worker=%worker_id, rule=%rule_name, "EventBridge rule deleted");
            Ok(())
        }
        Err(error) if is_remote_not_found(&error) => Ok(()),
        Err(error) if is_remote_access_denied(&error) => {
            warn!(worker=%worker_id, rule=%rule_name, error=%error, "DeleteRule denied; treating the EventBridge rule as gone");
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn is_remote_resource_conflict(error: &AlienError<CloudClientErrorData>) -> bool {
    matches!(
        &error.error,
        Some(CloudClientErrorData::RemoteResourceConflict { .. })
    )
}

/// Whether `tags` hold every one of `expected`.
fn carries_tags(
    tags: Option<&HashMap<String, String>>,
    expected: &HashMap<String, String>,
) -> bool {
    tags.is_some_and(|tags| {
        expected
            .iter()
            .all(|(key, value)| tags.get(key) == Some(value))
    })
}

fn replace_lambda_notification_config(
    notification_config: &mut NotificationConfiguration,
    replacement: LambdaFunctionConfiguration,
) {
    if let Some(replacement_id) = replacement.id.as_ref() {
        notification_config
            .lambda_function_configurations
            .retain(|config| config.id.as_ref() != Some(replacement_id));
    }
    notification_config
        .lambda_function_configurations
        .push(replacement);
}

impl AwsWorkerController {
    /// Point a schedule rule at the worker's function. On a protected install the verifier checks
    /// the target against the signed stack and sets it.
    async fn put_schedule_target(
        &self,
        ctx: &ResourceControllerContext<'_>,
        worker_id: &str,
        rule_name: &str,
        function_arn: &str,
    ) -> Result<()> {
        let targets = vec![EventBridgeTarget {
            id: "1".to_string(),
            arn: function_arn.to_string(),
        }];
        if let Some(release) = crate::core::verifier::protected_statements(ctx, worker_id)? {
            let aws_cfg = ctx.get_aws_config()?;
            let lambda = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
            let verifier = crate::core::verifier::LambdaVerifier::new(lambda, ctx.resource_prefix);
            let targets = serde_json::to_value(&targets).into_alien_error().context(
                ErrorData::CloudPlatformError {
                    message: "The schedule targets do not serialize".to_string(),
                    resource_id: Some(worker_id.to_string()),
                },
            )?;
            crate::core::verifier::apply_resource_write(
                &verifier,
                release,
                ctx.deployment_config.signed_config.as_ref(),
                worker_id,
                vec![crate::core::verifier::ResourceWrite::PutScheduleTargets {
                    rule: rule_name.to_string(),
                    targets,
                }],
            )
            .await?;
            return Ok(());
        }
        let aws_cfg = ctx.get_aws_config()?;
        ctx.service_provider
            .get_aws_eventbridge_client(aws_cfg)
            .await?
            .put_targets(PutTargetsRequest {
                rule: rule_name.to_string(),
                targets,
            })
            .await
            .context(ErrorData::CloudPlatformError {
                message: format!("Failed to add target to EventBridge rule '{}'", rule_name),
                resource_id: Some(worker_id.to_string()),
            })?;
        Ok(())
    }

    /// Write a bucket's notification document for this worker's storage trigger. On a protected
    /// install the verifier checks it against the signed stack and sends it unchanged.
    async fn put_storage_trigger_notification(
        &self,
        ctx: &ResourceControllerContext<'_>,
        worker_id: &str,
        storage_id: &str,
        bucket: &str,
        document: &NotificationConfiguration,
        bucket_may_be_gone: bool,
    ) -> Result<()> {
        let aws_cfg = ctx.get_aws_config()?;
        let lambda = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        if let Some(release) = crate::core::verifier::protected_statements(ctx, worker_id)? {
            let verifier = crate::core::verifier::LambdaVerifier::new(lambda, ctx.resource_prefix);
            let configuration = serde_json::to_value(document).into_alien_error().context(
                ErrorData::CloudPlatformError {
                    message: "The bucket notification document does not serialize".to_string(),
                    resource_id: Some(worker_id.to_string()),
                },
            )?;
            crate::core::verifier::apply_resource_write(
                &verifier,
                release,
                ctx.deployment_config.signed_config.as_ref(),
                worker_id,
                vec![
                    crate::core::verifier::ResourceWrite::PutWorkerBucketNotification {
                        storage: storage_id.to_string(),
                        bucket: bucket.to_string(),
                        configuration,
                    },
                ],
            )
            .await?;
            return Ok(());
        }
        ctx.service_provider
            .get_aws_s3_client(aws_cfg)
            .await?
            .put_bucket_notification_configuration(bucket, document)
            .await
            .or_else(|error| {
                if bucket_may_be_gone && is_remote_not_found(&error) {
                    Ok(())
                } else {
                    Err(error.context(ErrorData::CloudPlatformError {
                        message: format!(
                            "Failed to put notification configuration for bucket '{bucket}'"
                        ),
                        resource_id: Some(worker_id.to_string()),
                    }))
                }
            })
    }

    /// Remove exactly this Worker's entry, preserving all other destinations and filters.
    /// Repeated calls after a lost response are harmless; failures retain ownership.
    async fn remove_storage_notification(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
        storage: &ResourceRef,
    ) -> Result<()> {
        let worker = ctx.desired_resource_config::<Worker>()?;
        // A create that failed before assigning a function name cannot have installed
        // an S3 notification. No dependency or cloud lookup is needed to delete it.
        if self.worker_name.is_none()
            && self.arn.is_none()
            && self.s3_permission_statement_ids.is_empty()
        {
            return Ok(());
        }
        let worker_name = self.worker_name.as_deref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Worker name is required to identify its storage notification".into(),
                resource_id: Some(worker.id.clone()),
            })
        })?;
        let statement_id = format!("{worker_name}-s3-{}", storage.id);
        // A Storage that has left state, never got controller state, or never got a bucket
        // holds no notification of this Worker's, so there is nothing to remove.
        let controller =
            match ctx.require_dependency::<crate::storage::AwsStorageController>(storage) {
                Ok(controller) => controller,
                Err(error)
                    if matches!(
                        error.error,
                        Some(ErrorData::DependencyNotFound { .. })
                            | Some(ErrorData::DependencyNotReady { .. })
                    ) =>
                {
                    return Ok(())
                }
                Err(error) => return Err(error),
            };
        let Some(bucket) = controller.bucket_name.as_deref() else {
            return Ok(());
        };
        let client = ctx
            .service_provider
            .get_aws_s3_client(ctx.get_aws_config()?)
            .await?;
        let existing = client.get_bucket_notification_configuration(bucket).await;
        match existing {
            Ok(mut config) => {
                let count = config.lambda_function_configurations.len();
                config
                    .lambda_function_configurations
                    .retain(|entry| entry.id.as_deref() != Some(statement_id.as_str()));
                if config.lambda_function_configurations.len() != count {
                    self.put_storage_trigger_notification(
                        ctx,
                        &worker.id,
                        &storage.id,
                        bucket,
                        &config,
                        true,
                    )
                    .await?;
                }
            }
            Err(error) if is_remote_not_found(&error) => {}
            Err(error) => {
                return Err(error.context(ErrorData::CloudPlatformError {
                    message: format!("Failed to read notifications for bucket '{bucket}'"),
                    resource_id: Some(worker.id.clone()),
                }))
            }
        }
        self.s3_permission_statement_ids
            .retain(|id| id != &statement_id);
        Ok(())
    }

    async fn renew_certificate(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<()> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        if worker_config.public_endpoints.is_empty() || self.uses_custom_domain {
            return Ok(());
        }

        let Some(resource) = ctx
            .deployment_config
            .domain_metadata
            .as_ref()
            .and_then(|meta| meta.resources.get(&worker_config.id))
        else {
            return Ok(());
        };

        if resource.issued_at.is_none() || resource.issued_at == self.certificate_issued_at {
            return Ok(());
        }

        let Some(certificate_arn) = self.certificate_arn.clone() else {
            return Ok(());
        };
        let certificate_chain = resource.certificate_chain.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Certificate chain missing (certificate not issued)".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;
        let private_key = resource.private_key.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Private key missing (certificate not issued)".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let (leaf, chain) = split_certificate_chain(certificate_chain);
        let aws_cfg = ctx.get_aws_config()?;
        let acm_client = ctx.service_provider.get_aws_acm_client(aws_cfg).await?;

        // ACM rejects tags on a reimport; the certificate keeps the ones it was imported with.
        acm_client
            .reimport_certificate(
                alien_aws_clients::acm::ReimportCertificateRequest::builder()
                    .certificate_arn(certificate_arn)
                    .certificate(leaf)
                    .private_key(private_key.clone())
                    .maybe_certificate_chain(chain)
                    .build(),
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to re-import renewed certificate to ACM".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        self.certificate_issued_at = resource.issued_at.clone();

        Ok(())
    }

    /// True only when the runtime (not setup, not the cloud owner) deletes the network: a
    /// created network with Live lifecycle. A setup-owned (Frozen) network is deleted by the
    /// setup stack later, so the worker must not block its own teardown on it.
    fn owns_network(ctx: &ResourceControllerContext<'_>) -> bool {
        matches!(
            ctx.deployment_config.stack_settings.network,
            Some(NetworkSettings::Create { .. })
        ) && ctx
            .desired_stack
            .resources
            .get("default-network")
            .is_some_and(|entry| entry.lifecycle == alien_core::ResourceLifecycle::Live)
    }

    fn resolve_domain_info(
        ctx: &ResourceControllerContext<'_>,
        resource_id: &str,
    ) -> Result<Option<DomainInfo>> {
        let stack_settings = &ctx.deployment_config.stack_settings;
        if let Some(custom) = stack_settings
            .domains
            .as_ref()
            .and_then(|domains| domains.custom_domains.as_ref())
            .and_then(|domains| domains.get(resource_id))
        {
            let cert_arn = custom
                .certificate
                .aws
                .as_ref()
                .map(|cert| cert.certificate_arn.clone())
                .ok_or_else(|| {
                    AlienError::new(ErrorData::ResourceConfigInvalid {
                        message: "Custom domain requires an AWS certificate ARN".to_string(),
                        resource_id: Some(resource_id.to_string()),
                    })
                })?;

            return Ok(Some(DomainInfo {
                fqdn: custom.domain.clone(),
                certificate_id: None,
                certificate_arn: Some(cert_arn),
                uses_custom_domain: true,
            }));
        }

        let Some(resource) = ctx
            .deployment_config
            .domain_metadata
            .as_ref()
            .and_then(|metadata| metadata.resources.get(resource_id))
        else {
            return Ok(None);
        };

        Ok(Some(DomainInfo {
            fqdn: resource.fqdn.clone(),
            certificate_id: Some(resource.certificate_id.clone()),
            certificate_arn: None,
            uses_custom_domain: false,
        }))
    }

    fn ensure_domain_info(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
        config: &Worker,
    ) -> Result<bool> {
        let resource_id = config.id.as_str();
        if self.fqdn.is_some()
            && self.domain_name.is_some()
            && (self.certificate_id.is_some()
                || self.certificate_arn.is_some()
                || self.uses_custom_domain)
        {
            return Ok(true);
        }

        match Self::resolve_domain_info(ctx, resource_id)? {
            Some(domain_info) => {
                self.fqdn = Some(domain_info.fqdn.clone());
                self.domain_name = Some(domain_info.fqdn.clone());
                self.certificate_id = domain_info.certificate_id;
                self.certificate_arn = domain_info.certificate_arn;
                self.uses_custom_domain = domain_info.uses_custom_domain;
                if self.url.is_none() && !verifier::is_protected(ctx) {
                    self.url = config
                        .configured_primary_public_url(
                            ctx.deployment_config.public_endpoints.as_ref(),
                        )
                        .or_else(|| Some(format!("https://{}", domain_info.fqdn)));
                }
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Streaming forks to REST V1 — the only API Gateway flavor that both
    /// streams and carries a custom domain — while buffered workers stay on
    /// the V2 HTTP API.
    fn gateway_entry_state(worker: &Worker) -> AwsWorkerState {
        if worker_wants_streaming(worker) {
            AwsWorkerState::CreatingRestApi
        } else {
            AwsWorkerState::CreatingApiGateway
        }
    }

    /// Settles a domain name recorded before its create was confirmed. The name stays, now
    /// confirmed, when the domain exists with this worker's tags. It is forgotten when the
    /// domain does not exist or is not this worker's: a domain the role cannot read is one of
    /// those, because the read is granted only for domains carrying the stack's tags. Any other
    /// error keeps the name, so the delete retries.
    async fn confirm_recorded_domain(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
        worker_config: &Worker,
    ) -> Result<()> {
        let Some(domain_name) = self.domain_name.clone() else {
            return Ok(());
        };
        let aws_cfg = ctx.get_aws_config()?;
        // The delete runs against the config the worker was created with, which picked the
        // API Gateway flavor its domain was made in.
        let lookup = if worker_wants_streaming(worker_config) {
            let client = ctx
                .service_provider
                .get_aws_apigateway_client(aws_cfg)
                .await?;
            client
                .get_domain_name(&domain_name)
                .await
                .map(|domain| domain.tags)
        } else {
            let client = ctx
                .service_provider
                .get_aws_apigatewayv2_client(aws_cfg)
                .await?;
            client
                .get_domain_name(&domain_name)
                .await
                .map(|domain| domain.tags)
        };

        let ours = standard_resource_tags(ctx.resource_prefix, &worker_config.id);
        match lookup {
            Ok(tags) if carries_tags(tags.as_ref(), &ours) => {
                info!(worker=%worker_config.id, domain=%domain_name, "Recorded custom domain exists and is this worker's");
                self.domain_confirmed = true;
            }
            Ok(_) => {
                warn!(worker=%worker_config.id, domain=%domain_name, "Custom domain exists but is not this worker's; leaving it");
                self.forget_domain();
            }
            Err(error) if is_remote_not_found(&error) || is_remote_access_denied(&error) => {
                info!(worker=%worker_config.id, domain=%domain_name, "Recorded custom domain was never created");
                self.forget_domain();
            }
            Err(error) => {
                return Err(error.context(ErrorData::CloudPlatformError {
                    message: format!("Failed to look up custom domain '{domain_name}'"),
                    resource_id: Some(worker_config.id.clone()),
                }))
            }
        }
        Ok(())
    }

    /// Drops a domain this worker must not delete, with the mappings recorded under it.
    fn forget_domain(&mut self) {
        self.domain_name = None;
        self.domain_confirmed = false;
        self.api_mapping_id = None;
        self.rest_base_path = None;
    }

    /// The tags a domain create carries: this worker's ownership tags plus the create token.
    ///
    /// `None` means no token was saved yet: the caller records the new one and returns, and the
    /// create runs in the next step. The executor saves state only between steps, so a token
    /// generated in the step that calls create would be lost if the process stopped after AWS
    /// accepted the call, and the retry would reject the domain as not this worker's.
    fn domain_create_tags(
        &mut self,
        prefix: &str,
        resource_id: &str,
    ) -> Option<HashMap<String, String>> {
        let Some(token) = self.domain_create_token.clone() else {
            self.domain_create_token = Some(Uuid::new_v4().to_string());
            return None;
        };
        let mut tags = standard_resource_tags(prefix, resource_id);
        tags.insert(CREATE_ATTEMPT_TAG.to_string(), token);
        Some(tags)
    }

    fn foreign_function_error(
        function_name: &str,
        resource_id: &str,
        conflict: AlienError<CloudClientErrorData>,
    ) -> AlienError<ErrorData> {
        conflict.context(ErrorData::CloudPlatformError {
            message: format!(
                "Lambda function '{function_name}' already exists and was not created by this worker"
            ),
            resource_id: Some(resource_id.to_string()),
        })
    }

    fn foreign_domain_error(
        fqdn: &str,
        resource_id: &str,
        conflict: AlienError<CloudClientErrorData>,
    ) -> AlienError<ErrorData> {
        conflict.context(ErrorData::CloudPlatformError {
            message: format!(
                "API Gateway domain '{fqdn}' already exists and was not created by this worker"
            ),
            resource_id: Some(resource_id.to_string()),
        })
    }

    fn unexpected_update_wrapper_state(
        resource_id: &str,
        handler: &str,
        state: AwsWorkerState,
    ) -> AlienError<ErrorData> {
        AlienError::new(ErrorData::ResourceControllerConfigError {
            resource_id: resource_id.to_string(),
            message: format!("{handler} returned unexpected state during update: {state:?}"),
        })
    }
}

#[controller]
pub struct AwsWorkerController {
    /// On a protected install, the digest of the signed release and config the verifier last applied to
    /// this worker; a step carrying other ones updates the worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) applied_config: Option<String>,
    pub(crate) arn: Option<String>,
    pub(crate) url: Option<String>,
    /// The logical AWS Lambda worker name (stack prefix + id). Stored to expose in outputs.
    pub(crate) worker_name: Option<String>,
    /// Event source mapping UUIDs for queue triggers
    pub(crate) event_source_mappings: Vec<String>,
    /// Fully qualified domain name for public ingress
    pub(crate) fqdn: Option<String>,
    /// Certificate ID for auto-managed domains
    pub(crate) certificate_id: Option<String>,
    /// ACM certificate ARN (auto-imported or custom)
    pub(crate) certificate_arn: Option<String>,
    /// API Gateway HTTP API ID
    pub(crate) api_id: Option<String>,
    /// API Gateway integration ID
    pub(crate) integration_id: Option<String>,
    /// API Gateway route ID
    pub(crate) route_id: Option<String>,
    /// API Gateway stage name
    pub(crate) stage_name: Option<String>,
    /// API Gateway API mapping ID
    pub(crate) api_mapping_id: Option<String>,
    /// API Gateway REST (V1) API ID, set for streaming workers
    #[serde(default)]
    pub(crate) rest_api_id: Option<String>,
    /// REST API root resource ID
    #[serde(default)]
    pub(crate) rest_root_resource_id: Option<String>,
    /// REST API `{proxy+}` resource ID
    #[serde(default)]
    pub(crate) rest_proxy_resource_id: Option<String>,
    /// REST API deployment ID
    #[serde(default)]
    pub(crate) rest_deployment_id: Option<String>,
    /// REST API base path mapping key, stored verbatim from the API (the empty
    /// base path is the literal `(none)`, which deletion must address by key)
    #[serde(default)]
    pub(crate) rest_base_path: Option<String>,
    /// API Gateway custom domain name. Until `domain_confirmed` is set, this is only the name a
    /// create will use: the domain may not exist, or may not be this worker's.
    pub(crate) domain_name: Option<String>,
    /// Whether `domain_name` is known to be this worker's domain: CreateDomainName returned it,
    /// or a read found it carrying this worker's tags. Older versions recorded the name before
    /// creating the domain and saved no such flag, so their state reads as unconfirmed.
    #[serde(default)]
    pub(crate) domain_confirmed: bool,
    /// Token tagged on the domain by its create call, recorded before the call, so a retry
    /// after a lost response adopts that domain and no other.
    #[serde(default)]
    pub(crate) domain_create_token: Option<String>,
    /// Token tagged on the Lambda function by its create call, recorded before the call, so a
    /// retry after a lost response adopts that function and no other.
    #[serde(default)]
    pub(crate) function_create_token: Option<String>,
    /// Token tagged on the certificate this worker imports into ACM, recorded before the import
    /// so a retry after a lost response, and the delete, find that certificate and no other.
    #[serde(default)]
    pub(crate) certificate_import_token: Option<String>,
    /// Endpoint metadata for DNS controller
    pub(crate) load_balancer: Option<LoadBalancerState>,
    /// Timestamp when certificate was imported (for renewal detection)
    pub(crate) certificate_issued_at: Option<String>,
    /// Whether this resource uses a customer-managed domain
    pub(crate) uses_custom_domain: bool,
    /// Statement IDs for Lambda permissions granted to S3 for storage triggers
    pub(crate) s3_permission_statement_ids: Vec<String>,
    /// EventBridge rule names for schedule triggers
    pub(crate) eventbridge_rule_names: Vec<String>,
    /// Statement IDs for Lambda permissions granted to EventBridge for schedule triggers
    pub(crate) eventbridge_permission_statement_ids: Vec<String>,
    /// Set by the delete flow once it removed (or found gone) any recorded object, so a delete
    /// denied after that does not put the failed create back.
    #[serde(default)]
    pub(crate) delete_removed_something: bool,
    /// Sandbox image versions an environment write took out of the function's binding. An
    /// invocation that started before the function became Active with the new environment still
    /// holds the old binding until the function's maximum invocation time has passed. Absent in
    /// state saved by older versions.
    #[serde(default)]
    pub(crate) replaced_sandbox_versions: Vec<ReplacedSandboxVersion>,
    /// Wall-clock start of the external-network ENI wait, preserved across checkpoints.
    /// The execution role must retain its VPC permissions until this wait finishes.
    #[serde(default)]
    pub(crate) vpc_eni_wait_started_at: Option<chrono::DateTime<Utc>>,
    /// Wall-clock start of the current wait for a Lambda create or update to finish. A stored
    /// start keeps the deadline fixed however often the stack steps and across restarts.
    /// Cleared by every step that starts a Lambda operation, so a wait never inherits the start
    /// of one it interrupted (a delete that cuts into a create, say). Also cleared when the wait
    /// ends, and on retry (the `wait_for_*_started_at` name tells the controller macro to reset
    /// it), so a retry gets a full window.
    #[serde(default)]
    pub(crate) wait_for_lambda_started_at: Option<chrono::DateTime<Utc>>,
    /// Wall-clock start of the wait for the image to be replicated into the function's region,
    /// set by the first check that finds it missing and cleared once it is present. Stored so
    /// the 15-minute bound survives restarts; the `wait_for_*_started_at` name makes a retry
    /// start a fresh window.
    #[serde(default)]
    pub(crate) wait_for_image_started_at: Option<chrono::DateTime<Utc>>,
    /// Retention in days last set on the worker's log group. Workers whose group got a
    /// different value (from earlier code, or none because the role was not allowed) differ
    /// from `AWS_LOG_RETENTION_DAYS`, and Ready sets it.
    #[serde(default)]
    pub(crate) log_retention_days: Option<i32>,
    /// The log action the management role was denied the last time it set up the log group,
    /// with what AWS said, reported in the heartbeat until a later attempt succeeds.
    #[serde(default)]
    pub(crate) log_group_denial: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadBalancerEndpoint {
    pub dns_name: String,
    pub hosted_zone_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadBalancerState {
    pub endpoint: Option<LoadBalancerEndpoint>,
}

struct DomainInfo {
    fqdn: String,
    certificate_id: Option<String>,
    certificate_arn: Option<String>,
    uses_custom_domain: bool,
}

/// The warning a worker's heartbeat carries while the management role cannot give the
/// worker's log group its retention period.
fn log_retention_issue(
    aws_worker_name: &str,
    denial: Option<&str>,
) -> Option<HeartbeatCollectionIssue> {
    denial.map(|denial| HeartbeatCollectionIssue {
        source: "log-retention".to_string(),
        reason: HeartbeatCollectionIssueReason::Forbidden,
        severity: HeartbeatIssueSeverity::Warning,
        message: format!(
            "The management role cannot set the retention of log group \
             '/aws/lambda/{aws_worker_name}', so its logs are not kept for \
             {AWS_LOG_RETENTION_DAYS} days. Run a setup update to grant it. {denial}"
        ),
    })
}

fn emit_aws_lambda_worker_heartbeat(
    ctx: &ResourceControllerContext<'_>,
    worker_config: &Worker,
    aws_worker_name: &str,
    function_info: &FunctionConfiguration,
    log_retention_issue: Option<HeartbeatCollectionIssue>,
) {
    ctx.emit_heartbeat(ResourceHeartbeat {
        deployment_id: None,
        resource_id: worker_config.id.clone(),
        resource_type: Worker::RESOURCE_TYPE,
        controller_platform: Platform::Aws,
        backend: HeartbeatBackend::Aws,
        observed_at: Utc::now(),
        data: ResourceHeartbeatData::Worker(WorkerHeartbeatData::AwsLambda(
            AwsLambdaWorkerHeartbeatData {
                status: WorkloadHeartbeatStatus {
                    health: ObservedHealth::Healthy,
                    lifecycle: ProviderLifecycleState::Running,
                    message: Some(format!("AWS Lambda function '{aws_worker_name}' is active")),
                    stale: false,
                    partial: false,
                    collection_issues: log_retention_issue.into_iter().collect(),
                },
                function_name: function_info
                    .function_name
                    .clone()
                    .unwrap_or_else(|| aws_worker_name.to_string()),
                runtime: None,
                package_type: None,
                memory_size_mb: None,
                timeout_seconds: None,
                version: None,
                revision_id: None,
                last_modified: None,
                state: function_info.state.clone(),
                state_reason: None,
                state_reason_code: None,
                last_update_status: function_info.last_update_status.clone(),
                last_update_status_reason: None,
                last_update_status_reason_code: None,
                code_sha256: None,
                layer_count: 0,
                function_url_auth_type: None,
                function_url_cors_present: false,
                trigger_count: worker_config.triggers.len() as u32,
            },
        )),
        raw: vec![],
    });
}

/// Streaming REST (V1) exposure is opt-in per worker through
/// `WORKER_RESPONSE_STREAMING=true` in its environment.
fn worker_wants_streaming(worker: &Worker) -> bool {
    worker
        .environment
        .get("WORKER_RESPONSE_STREAMING")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// A sandbox image version that an environment write took out of a function's binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReplacedSandboxVersion {
    /// The binding variable that named the version.
    pub(crate) variable: String,
    pub(crate) version: String,
    /// When the function became Active with the new environment; `None` while that write is
    /// still being applied (the old binding stays protected).
    #[serde(default)]
    pub(crate) replaced_at: Option<chrono::DateTime<Utc>>,
}

/// How long an invocation that started before an environment write can keep running: Lambda's
/// 15-minute maximum, plus a margin for clock skew and the write taking effect.
const REPLACED_BINDING_PROTECTION: chrono::Duration = chrono::Duration::seconds(15 * 60 + 60);

/// The sandbox image version each binding variable in `variables` names.
fn sandbox_versions_in<'a>(
    variables: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> std::collections::BTreeMap<String, String> {
    variables
        .into_iter()
        .filter(|(name, _)| name.starts_with("ALIEN_") && name.ends_with("_BINDING"))
        .filter_map(|(name, value)| {
            let value = serde_json::from_str::<serde_json::Value>(value).ok()?;
            let version = value.get("imageVersion")?.as_str()?;
            Some((name.clone(), version.to_string()))
        })
        .collect()
}

impl AwsWorkerController {
    /// Reads the function's live environment right before a write of `request_environment` and
    /// returns the sandbox versions the write takes out of its binding. Reading the live
    /// function, not remembered state, covers workers whose state predates this tracking.
    async fn sandbox_versions_leaving(
        client: &dyn alien_aws_clients::lambda::LambdaApi,
        function_name: &str,
        request_environment: Option<&Environment>,
    ) -> Result<Vec<(String, String)>> {
        let live = client
            .get_function_environment(function_name)
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to read the worker's environment before changing it".to_string(),
                resource_id: Some(function_name.to_string()),
            })?;
        let incoming = sandbox_versions_in(
            request_environment
                .and_then(|environment| environment.variables.as_ref())
                .into_iter()
                .flatten(),
        );
        Ok(sandbox_versions_in(&live)
            .into_iter()
            .filter(|(variable, version)| incoming.get(variable) != Some(version))
            .collect())
    }

    /// Records, before the write is sent, the versions it takes out. They stay protected until
    /// [`Self::settle_replaced_sandbox_versions`] starts their window.
    fn note_replaced_sandbox_versions(&mut self, leaving: Vec<(String, String)>) {
        for (variable, version) in leaving {
            let known = self
                .replaced_sandbox_versions
                .iter_mut()
                .find(|r| r.variable == variable && r.version == version);
            match known {
                // Moved off again before the earlier write settled, or back: restart.
                Some(known) => known.replaced_at = None,
                None => self.replaced_sandbox_versions.push(ReplacedSandboxVersion {
                    variable,
                    version,
                    replaced_at: None,
                }),
            }
        }
    }

    /// Starts the protection window of every pending replaced version: the function is now
    /// Active with the new environment, so only invocations already running hold the old one.
    fn settle_replaced_sandbox_versions(&mut self, now: chrono::DateTime<Utc>) {
        self.replaced_sandbox_versions.retain(|replaced| {
            replaced
                .replaced_at
                .map_or(true, |at| now - at < REPLACED_BINDING_PROTECTION)
        });
        for replaced in &mut self.replaced_sandbox_versions {
            replaced.replaced_at.get_or_insert(now);
        }
    }

    /// Replaced versions of `variable` that invocations may still hold at `now`.
    fn protected_replaced_versions(
        &self,
        variable: &str,
        now: chrono::DateTime<Utc>,
    ) -> Vec<String> {
        self.replaced_sandbox_versions
            .iter()
            .filter(|replaced| {
                replaced.variable == variable
                    && replaced
                        .replaced_at
                        .map_or(true, |at| now - at < REPLACED_BINDING_PROTECTION)
            })
            .map(|replaced| replaced.version.clone())
            .collect()
    }
}

#[cfg(test)]
impl AwsWorkerController {
    /// Records a settled replacement at `at`, as a finished environment write does.
    pub(crate) fn note_replaced_for_test(
        &mut self,
        variable: &str,
        version: &str,
        at: Option<chrono::DateTime<Utc>>,
    ) {
        self.replaced_sandbox_versions.push(ReplacedSandboxVersion {
            variable: variable.to_string(),
            version: version.to_string(),
            replaced_at: at,
        });
    }
}

#[controller]
impl AwsWorkerController {
    /// The sandbox image version the live Lambda function launches sessions on, read from the
    /// binding variable the function runs with, not from the release being applied: a worker
    /// that has not been updated yet still launches the version its environment names.
    async fn launchable_sandbox_versions(
        &self,
        ctx: &ResourceControllerContext<'_>,
        _dependent_id: &str,
        sandbox_id: &str,
    ) -> Result<crate::core::LaunchableSandboxVersions> {
        use crate::core::LaunchableSandboxVersions::{Known, Unproven};
        // No function was ever created: nothing can launch a session.
        let Some(function_name) = self.worker_name.as_deref() else {
            return Ok(Known(Vec::new()));
        };
        let client = ctx
            .service_provider
            .get_aws_lambda_client(ctx.get_aws_config()?)
            .await?;
        let live = client
            .get_function_environment(function_name)
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to read the worker's environment to see which sandbox image \
                          versions it launches"
                    .to_string(),
                resource_id: Some(function_name.to_string()),
            })?;
        let Some(binding) = live.get(&alien_core::bindings::binding_env_var_name(sandbox_id))
        else {
            // The function runs without a binding for this sandbox now, but invocations that
            // started before it was unlinked still hold the one it had.
            return Ok(Known(self.protected_replaced_versions(
                &alien_core::bindings::binding_env_var_name(sandbox_id),
                Utc::now(),
            )));
        };
        // Names only in reasons: binding values can carry secrets.
        let version = serde_json::from_str::<serde_json::Value>(binding)
            .ok()
            .and_then(|binding| binding.get("imageVersion")?.as_str().map(str::to_string));
        let variable = alien_core::bindings::binding_env_var_name(sandbox_id);
        let now = Utc::now();
        Ok(match version {
            Some(version) => {
                // Invocations that began before the last write still hold the binding it
                // replaced.
                let mut versions = vec![version];
                for replaced in self.protected_replaced_versions(&variable, now) {
                    if !versions.contains(&replaced) {
                        versions.push(replaced);
                    }
                }
                Known(versions)
            }
            None => Unproven {
                reason: "its sandbox binding does not name a concrete image version".to_string(),
            },
        })
    }

    // DeleteStart only routes. The API gateway step deletes the mapping, domain and API one
    // by one and records each removal, so a denial part-way through it is not mistaken for
    // nothing deleted.
    fn nothing_deleted_yet(&self) -> bool {
        matches!(
            self.state,
            AwsWorkerState::DeleteStart | AwsWorkerState::DeletingApiGateway
        ) && !self.delete_removed_something
    }

    // ─────────────── CREATE FLOW ──────────────────────────────
    #[flow_entry(Create)]
    #[handler(
        state = CreateStart,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn create_start(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let cfg = ctx.desired_resource_config::<Worker>()?;
        info!(name=%cfg.id, code=?cfg.code, "Initiating creation");

        // Product limitation: Only allow at most one queue trigger per worker
        let queue_trigger_count = cfg
            .triggers
            .iter()
            .filter(|trigger| matches!(trigger, alien_core::WorkerTrigger::Queue { .. }))
            .count();

        if queue_trigger_count > 1 {
            return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                message: format!(
                    "Worker '{}' has {} queue triggers, but only one queue trigger per worker is currently supported",
                    cfg.id, queue_trigger_count
                ),
                resource_id: Some(cfg.id.clone()),
            }));
        }

        // Get the ServiceAccount for this worker's permission profile
        let service_account_id = format!("{}-sa", cfg.get_permissions());
        let service_account_ref = ResourceRef::new(
            alien_core::ServiceAccount::RESOURCE_TYPE,
            service_account_id.to_string(),
        );

        // Get the ServiceAccount's role ARN
        let service_account_state = ctx
            .require_dependency::<crate::service_account::AwsServiceAccountController>(
                &service_account_ref,
            )?;

        let role_arn = service_account_state
            .role_arn
            .as_deref()
            .ok_or_else(|| {
                AlienError::new(ErrorData::DependencyNotReady {
                    resource_id: cfg.id().to_string(),
                    dependency_id: service_account_id.to_string(),
                })
            })?
            .to_string();

        let image_uri = match &cfg.code {
            alien_core::WorkerCode::Image { image } => image.clone(),
            alien_core::WorkerCode::Source { .. } => {
                return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                    message: "Worker is configured with source code, but only pre-built images are supported".to_string(),
                    resource_id: Some(cfg.id.clone()),
                }));
            }
        };

        // Resolve proxy URIs to native ECR URIs. Lambda can only pull from ECR.
        // The release stores proxy URIs; native_image_host carries the ECR prefix.
        let image_uri = if let Some(ref native_host) = ctx.deployment_config.native_image_host {
            alien_core::image_rewrite::resolve_native_image_uri(&image_uri, native_host)
                .unwrap_or(image_uri)
        } else {
            image_uri
        };

        // Lambda requires container images in the same region as the worker.
        // If the image URI points to ECR in a different region (e.g., the management
        // region), rewrite it to reference the local region where the replicated copy
        // lives. ECR private image replication must be configured separately.
        let presence = Self::ensure_image_replicated(ctx, aws_cfg, &image_uri, &cfg.id).await?;
        if let Some(wait) = self.wait_for_image(presence, CreateStart, &cfg.id)? {
            return Ok(wait);
        }
        let image_uri = Self::rewrite_ecr_region_if_needed(&image_uri, &aws_cfg.region);

        let code = FunctionCode::builder().image_uri(image_uri).build();
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &cfg.id);
        let mut function_tags = standard_resource_tags(ctx.resource_prefix, &cfg.id);
        function_tags.insert("Name".to_string(), aws_worker_name.clone());

        if !cfg.public_endpoints.is_empty() {
            match Self::resolve_domain_info(ctx, &cfg.id)? {
                Some(domain_info) => {
                    self.fqdn = Some(domain_info.fqdn.clone());
                    self.certificate_id = domain_info.certificate_id;
                    self.certificate_arn = domain_info.certificate_arn;
                    self.uses_custom_domain = domain_info.uses_custom_domain;
                    self.domain_name = Some(domain_info.fqdn.clone());

                    // Check for URL override in deployment config, otherwise use domain FQDN
                    if !verifier::is_protected(ctx) {
                        self.url = cfg
                            .configured_primary_public_url(
                                ctx.deployment_config.public_endpoints.as_ref(),
                            )
                            .or_else(|| Some(format!("https://{}", domain_info.fqdn)));
                    }
                }
                None => {
                    // Standalone mode: no domain metadata available.
                    // Use API Gateway with its default endpoint URL (no custom domain).
                    // The URL will be set after API Gateway creation.
                    info!(
                        worker=%cfg.id,
                        "No domain metadata — will use API Gateway default endpoint (standalone mode)"
                    );
                }
            }
        }

        // Prepare environment variables
        let env_vars = self
            .prepare_environment_variables(&cfg.environment, &cfg.links, ctx, &aws_worker_name)
            .await?;

        let environment = if !env_vars.is_empty() {
            Some(Environment::builder().variables(env_vars).build())
        } else {
            None
        };

        // Get VPC configuration if a Network resource exists
        let vpc_config = linked_containers::vpc_config(ctx, self.get_vpc_config(ctx)?).await?;
        if vpc_config.is_some() {
            info!(name=%aws_worker_name, "Configuring Lambda worker to run inside VPC");
        }

        // The create token is saved by a step of its own, after the checks above and before the
        // step's first call that changes anything. The executor saves state only between steps,
        // so a token made in the creating step would be lost if the process stopped after Lambda
        // accepted the call.
        let Some(create_token) = self.function_create_token.clone() else {
            self.function_create_token = Some(Uuid::new_v4().to_string());
            return Ok(HandlerAction::Continue {
                state: CreateStart,
                suggested_delay: None,
            });
        };
        function_tags.insert(CREATE_ATTEMPT_TAG.to_string(), create_token);

        self.ensure_log_group(ctx, aws_cfg, &aws_worker_name, &cfg.id)
            .await?;

        let request = CreateFunctionRequest::builder()
            .function_name(aws_worker_name.clone())
            .role(role_arn)
            .code(code)
            .package_type("Image".to_string())
            .description(format!("Runtime worker: {}", cfg.id))
            .timeout(cfg.timeout_seconds as i32)
            .memory_size(cfg.memory_mb as i32)
            .publish(false)
            .tags(function_tags.clone())
            .maybe_environment(environment)
            .architectures(vec!["arm64".to_string()])
            .maybe_vpc_config(vpc_config)
            .build();

        // On a protected install management may not create the function: the verifier checks
        // this very request against the signed release and sends it.
        if let Some(statements) = verifier::protected_statements(ctx, &cfg.id)? {
            let write = verifier::CloudWrite::CreateFunction(verifier::CloudWrite::body(&request)?);
            self.arn = match self
                .write_through_verifier(ctx, statements, &cfg.id, &aws_worker_name, vec![write])
                .await
            {
                Ok(written) => written.answers[0]["functionArn"]
                    .as_str()
                    .map(str::to_string),
                // Our own earlier call may have created it before its answer was lost: that
                // function carries this create's token.
                Err(error) => match client.get_function(&aws_worker_name).await {
                    Ok(existing) if carries_tags(existing.tags.as_ref(), &function_tags) => {
                        info!(name=%aws_worker_name, "Function already exists and carries this create's token; adopting it");
                        existing.configuration.function_arn
                    }
                    _ => return Err(error),
                },
            };
            self.applied_config = verifier::statements_digest(ctx)?;
            self.worker_name = Some(aws_worker_name);
            self.wait_for_lambda_started_at = None;
            return Ok(HandlerAction::Continue {
                state: CreateWaitForActive,
                suggested_delay: Some(Duration::from_secs(3)),
            });
        }

        let function_arn = match client.create_function(request).await {
            Ok(response) => response.function_arn,
            Err(error) if is_remote_resource_conflict(&error) => {
                // Function names are unique per account and region, and CreateFunction takes no
                // client token. Our own earlier call may have created the function before its
                // response was lost: that function carries this create's token, any other does
                // not. The read is granted only on functions tagged for this stack, so a denied
                // read means the function is not ours.
                match client.get_function(&aws_worker_name).await {
                    Ok(existing) if carries_tags(existing.tags.as_ref(), &function_tags) => {
                        info!(name=%aws_worker_name, "Function already exists and carries this create's token; adopting it");
                        existing.configuration.function_arn
                    }
                    Ok(_) => {
                        return Err(Self::foreign_function_error(
                            &aws_worker_name,
                            &cfg.id,
                            error,
                        ))
                    }
                    Err(lookup)
                        if is_remote_not_found(&lookup) || is_remote_access_denied(&lookup) =>
                    {
                        return Err(Self::foreign_function_error(
                            &aws_worker_name,
                            &cfg.id,
                            error,
                        ))
                    }
                    Err(lookup) => {
                        return Err(lookup.context(ErrorData::CloudPlatformError {
                            message: format!(
                                "Failed to look up Lambda function '{aws_worker_name}' after a create conflict"
                            ),
                            resource_id: Some(cfg.id.clone()),
                        }))
                    }
                }
            }
            Err(error) => {
                return Err(error.context(ErrorData::CloudPlatformError {
                    message: "Failed to create Lambda worker".to_string(),
                    resource_id: Some(cfg.id.clone()),
                }))
            }
        };

        self.arn = function_arn;
        self.worker_name = Some(aws_worker_name.clone());
        info!(name=%aws_worker_name, arn=%self.arn.as_deref().unwrap_or("unknown"), "Worker created, waiting for active state");

        self.wait_for_lambda_started_at = None;
        Ok(HandlerAction::Continue {
            state: CreateWaitForActive,
            suggested_delay: Some(Duration::from_secs(3)),
        })
    }

    #[handler(
        state = CreateWaitForActive,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn create_wait_for_active(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &worker_config.id);
        debug!(name=%aws_worker_name, "Checking worker state");

        let response = client
            .get_function_configuration(&aws_worker_name, None)
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to get Lambda worker configuration".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        if let Some(stay) =
            self.poll_lambda_wait(ctx, &response, &worker_config.id, "Lambda function create")?
        {
            return Ok(stay);
        }

        if !worker_config.public_endpoints.is_empty() {
            let has_domain_info = self.ensure_domain_info(ctx, &worker_config)?;
            let next_state = if has_domain_info {
                // Platform mode: wait for certificate then create API Gateway + custom domain
                WaitingForCertificate
            } else {
                // Standalone mode: skip certificate/custom domain, use API Gateway default endpoint
                Self::gateway_entry_state(&worker_config)
            };
            Ok(HandlerAction::Continue {
                state: next_state,
                suggested_delay: Some(Duration::from_secs(2)),
            })
        } else {
            Ok(HandlerAction::Continue {
                state: ApplyingResourcePermissions,
                suggested_delay: Some(Duration::from_secs(2)),
            })
        }
    }

    #[handler(
        state = WaitingForCertificate,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn waiting_for_certificate(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let metadata = ctx
            .deployment_config
            .domain_metadata
            .as_ref()
            .and_then(|meta| meta.resources.get(&worker_config.id));

        let status = metadata.map(|m| &m.certificate_status);
        if !self.ensure_domain_info(ctx, &worker_config)? {
            return Ok(HandlerAction::Continue {
                state: Self::gateway_entry_state(&worker_config),
                suggested_delay: Some(Duration::from_secs(1)),
            });
        }
        if self.uses_custom_domain && self.certificate_arn.is_some() {
            return Ok(HandlerAction::Continue {
                state: Self::gateway_entry_state(&worker_config),
                suggested_delay: Some(Duration::from_secs(1)),
            });
        }

        match status {
            Some(CertificateStatus::Issued) => Ok(HandlerAction::Continue {
                state: ImportingCertificate,
                suggested_delay: None,
            }),
            Some(CertificateStatus::Failed) => {
                Err(AlienError::new(ErrorData::CloudPlatformError {
                    message: "Certificate issuance failed".to_string(),
                    resource_id: Some(worker_config.id.clone()),
                }))
            }
            _ => Ok(HandlerAction::Stay {
                max_times: Some(CERTIFICATE_WAIT_MAX_POLLS),
                suggested_delay: Some(Duration::from_secs(CERTIFICATE_WAIT_POLL_SECS)),
            }),
        }
    }

    #[handler(
        state = ImportingCertificate,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn importing_certificate(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        self.ensure_domain_info(ctx, &worker_config)?;
        if self.certificate_arn.is_some() {
            // A recorded certificate is not imported again.
            return Ok(HandlerAction::Continue {
                state: Self::gateway_entry_state(&worker_config),
                suggested_delay: None,
            });
        }
        let resource = ctx
            .deployment_config
            .domain_metadata
            .as_ref()
            .and_then(|meta| meta.resources.get(&worker_config.id))
            .ok_or_else(|| {
                AlienError::new(ErrorData::ResourceConfigInvalid {
                    message: "Domain metadata missing for certificate import".to_string(),
                    resource_id: Some(worker_config.id.clone()),
                })
            })?;

        // Certificate data is included in DeploymentConfig
        let certificate_chain = resource.certificate_chain.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Certificate chain missing (certificate not issued)".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;
        let private_key = resource.private_key.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Private key missing (certificate not issued)".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let (leaf, chain) = split_certificate_chain(certificate_chain);

        // The token is saved by a step of its own, before the step that imports. The executor
        // saves state only between steps, so a token made in the importing step would be lost
        // if the process stopped after ACM accepted the import, and the retry would import a
        // second certificate.
        let Some(token) = self.certificate_import_token.clone() else {
            self.certificate_import_token = Some(Uuid::new_v4().to_string());
            return Ok(HandlerAction::Continue {
                state: ImportingCertificate,
                suggested_delay: None,
            });
        };

        let aws_cfg = ctx.get_aws_config()?;
        let acm_client = ctx.service_provider.get_aws_acm_client(aws_cfg).await?;
        // Every ImportCertificate without an ARN makes a new certificate, so an earlier import
        // under this token whose response was lost is looked up first.
        let earlier_import = certificates_imported_with_token(acm_client.as_ref(), &token)
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to look up certificates imported by an earlier attempt"
                    .to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?
            .and_then(|found| found.into_iter().next());
        let certificate_arn = match earlier_import {
            Some(certificate_arn) => {
                info!(worker=%worker_config.id, certificate_arn=%certificate_arn, "Adopting the certificate an earlier import made");
                certificate_arn
            }
            None => {
                let tags = standard_resource_tags(ctx.resource_prefix, &worker_config.id)
                    .into_iter()
                    .map(|(key, value)| alien_aws_clients::acm::Tag { key, value })
                    .collect();
                acm_client
                    .import_certificate(
                        alien_aws_clients::acm::ImportCertificateRequest::builder()
                            .certificate(leaf)
                            .private_key(private_key.clone())
                            .maybe_certificate_chain(chain)
                            .tags(with_import_token(tags, &token))
                            .build(),
                    )
                    .await
                    .context(ErrorData::CloudPlatformError {
                        message: "Failed to import certificate to ACM".to_string(),
                        resource_id: Some(worker_config.id.clone()),
                    })?
                    .certificate_arn
            }
        };

        self.certificate_arn = Some(certificate_arn);

        // Store issued_at timestamp for renewal detection
        self.certificate_issued_at = resource.issued_at.clone();

        Ok(HandlerAction::Continue {
            state: Self::gateway_entry_state(&worker_config),
            suggested_delay: None,
        })
    }

    #[handler(
        state = CreatingApiGateway,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_api_gateway(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        // Streaming workers reroute to REST V1 (see gateway_entry_state).
        if worker_wants_streaming(&worker_config) {
            return Ok(HandlerAction::Continue {
                state: CreatingRestApi,
                suggested_delay: None,
            });
        }

        if self.api_id.is_some() {
            return Ok(HandlerAction::Continue {
                state: CreatingApiIntegration,
                suggested_delay: Some(Duration::from_secs(1)),
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx
            .service_provider
            .get_aws_apigatewayv2_client(aws_cfg)
            .await?;
        let api_tags = standard_resource_tags(ctx.resource_prefix, &worker_config.id);

        let api = client
            .create_api(
                CreateApiRequest::builder()
                    .name(format!("{}-{}-api", ctx.resource_prefix, worker_config.id))
                    .protocol_type("HTTP".to_string())
                    .tags(api_tags)
                    .build(),
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to create API Gateway HTTP API".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        let api_id = api.api_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::CloudPlatformError {
                message: "API Gateway ID not returned".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        self.api_id = Some(api_id);

        Ok(HandlerAction::Continue {
            state: CreatingApiIntegration,
            suggested_delay: Some(Duration::from_secs(1)),
        })
    }

    #[handler(
        state = CreatingApiIntegration,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_api_integration(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        if self.integration_id.is_some() {
            return Ok(HandlerAction::Continue {
                state: CreatingApiRoute,
                suggested_delay: Some(Duration::from_secs(1)),
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx
            .service_provider
            .get_aws_apigatewayv2_client(aws_cfg)
            .await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        let api_id = self.api_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "API ID missing for integration".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let function_arn = self.arn.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Worker ARN missing for integration".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let integration = client
            .create_integration(
                &api_id,
                CreateIntegrationRequest::builder()
                    .integration_type("AWS_PROXY".to_string())
                    .integration_uri(function_arn)
                    .payload_format_version("2.0".to_string())
                    .build(),
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to create API integration".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        let integration_id = integration.integration_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::CloudPlatformError {
                message: "Integration ID not returned".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        self.integration_id = Some(integration_id.clone());

        Ok(HandlerAction::Continue {
            state: CreatingApiRoute,
            suggested_delay: Some(Duration::from_secs(1)),
        })
    }

    #[handler(
        state = CreatingApiRoute,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_api_route(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        if self.route_id.is_some() {
            return Ok(HandlerAction::Continue {
                state: CreatingApiStage,
                suggested_delay: Some(Duration::from_secs(1)),
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx
            .service_provider
            .get_aws_apigatewayv2_client(aws_cfg)
            .await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        let api_id = self.api_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "API ID missing for route".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let integration_id = self.integration_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Integration ID missing for route".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let route = client
            .create_route(
                &api_id,
                CreateRouteRequest::builder()
                    .route_key("$default".to_string())
                    .target(format!("integrations/{}", integration_id))
                    .build(),
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to create API route".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        self.route_id = route.route_id.clone();

        Ok(HandlerAction::Continue {
            state: CreatingApiStage,
            suggested_delay: Some(Duration::from_secs(1)),
        })
    }

    #[handler(
        state = CreatingApiStage,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_api_stage(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        if self.stage_name.is_some() {
            let aws_cfg = ctx.get_aws_config()?;
            let api_id = self.api_id.clone().ok_or_else(|| {
                AlienError::new(ErrorData::ResourceConfigInvalid {
                    message: "API ID missing for default endpoint".to_string(),
                    resource_id: Some(worker_config.id.clone()),
                })
            })?;
            if self.fqdn.is_some() {
                return Ok(HandlerAction::Continue {
                    state: CreatingApiDomain,
                    suggested_delay: Some(Duration::from_secs(1)),
                });
            }

            if !verifier::is_protected(ctx) {
                self.url = Some(format!(
                    "https://{}.execute-api.{}.amazonaws.com",
                    api_id, aws_cfg.region
                ));
            }
            return Ok(HandlerAction::Continue {
                state: AddingApiGatewayPermission,
                suggested_delay: Some(Duration::from_secs(1)),
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx
            .service_provider
            .get_aws_apigatewayv2_client(aws_cfg)
            .await?;

        let api_id = self.api_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "API ID missing for stage".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let stage = client
            .create_stage(
                &api_id,
                CreateStageRequest::builder()
                    .stage_name("$default".to_string())
                    .auto_deploy(true)
                    .tags(standard_resource_tags(
                        ctx.resource_prefix,
                        &worker_config.id,
                    ))
                    .build(),
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to create API stage".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        self.stage_name = stage.stage_name.clone().or(Some("$default".to_string()));

        if self.fqdn.is_some() {
            // Platform mode: proceed to custom domain setup
            Ok(HandlerAction::Continue {
                state: CreatingApiDomain,
                suggested_delay: Some(Duration::from_secs(1)),
            })
        } else {
            // Standalone mode: use the default API Gateway endpoint URL
            let aws_cfg = ctx.get_aws_config()?;
            let region = &aws_cfg.region;
            let default_url = format!("https://{}.execute-api.{}.amazonaws.com", api_id, region);
            info!(
                worker=%worker_config.id,
                url=%default_url,
                "Using API Gateway default endpoint (no custom domain)"
            );
            if !verifier::is_protected(ctx) {
                self.url = Some(default_url);
            }
            Ok(HandlerAction::Continue {
                state: AddingApiGatewayPermission,
                suggested_delay: Some(Duration::from_secs(1)),
            })
        }
    }

    #[handler(
        state = CreatingApiDomain,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_api_domain(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        if self.load_balancer.is_some() {
            return Ok(HandlerAction::Continue {
                state: CreatingApiMapping,
                suggested_delay: Some(Duration::from_secs(1)),
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx
            .service_provider
            .get_aws_apigatewayv2_client(aws_cfg)
            .await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        let fqdn = self.fqdn.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "FQDN missing for API domain".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let cert_arn = self.certificate_arn.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Certificate ARN missing for API domain".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let Some(tags) = self.domain_create_tags(ctx.resource_prefix, &worker_config.id) else {
            return Ok(HandlerAction::Continue {
                state: CreatingApiDomain,
                suggested_delay: None,
            });
        };
        let domain = match client
            .create_domain_name(
                CreateDomainNameRequest::builder()
                    .domain_name(fqdn.clone())
                    .domain_name_configurations(vec![DomainNameConfiguration::builder()
                        .certificate_arn(cert_arn)
                        .endpoint_type("REGIONAL".to_string())
                        .security_policy("TLS_1_2".to_string())
                        .build()])
                    .tags(tags.clone())
                    .build(),
            )
            .await
        {
            Ok(domain) => domain,
            Err(error) if is_remote_resource_conflict(&error) => {
                // Our own earlier attempt may have created it before its response was lost.
                match client.get_domain_name(&fqdn).await {
                    Ok(existing) if carries_tags(existing.tags.as_ref(), &tags) => existing,
                    Ok(_) => {
                        return Err(Self::foreign_domain_error(&fqdn, &worker_config.id, error))
                    }
                    Err(lookup)
                        if is_remote_not_found(&lookup) || is_remote_access_denied(&lookup) =>
                    {
                        return Err(Self::foreign_domain_error(&fqdn, &worker_config.id, error))
                    }
                    Err(lookup) => {
                        return Err(lookup.context(ErrorData::CloudPlatformError {
                            message: format!(
                                "Failed to look up API domain '{fqdn}' after a create conflict"
                            ),
                            resource_id: Some(worker_config.id.clone()),
                        }))
                    }
                }
            }
            Err(error) => {
                return Err(error.context(ErrorData::CloudPlatformError {
                    message: "Failed to create API domain name".to_string(),
                    resource_id: Some(worker_config.id.clone()),
                }))
            }
        };
        self.domain_name = Some(fqdn);
        self.domain_confirmed = true;

        let endpoint = domain
            .domain_name_configurations
            .as_ref()
            .and_then(|configs| configs.first())
            .and_then(|config| {
                let dns_name = config.api_gateway_domain_name.clone()?;
                let hosted_zone_id = config.hosted_zone_id.clone()?;
                Some(LoadBalancerEndpoint {
                    dns_name,
                    hosted_zone_id,
                })
            });

        self.load_balancer = Some(LoadBalancerState { endpoint });

        Ok(HandlerAction::Continue {
            state: CreatingApiMapping,
            suggested_delay: Some(Duration::from_secs(1)),
        })
    }

    #[handler(
        state = CreatingApiMapping,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_api_mapping(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        if self.api_mapping_id.is_some() {
            return Ok(HandlerAction::Continue {
                state: AddingApiGatewayPermission,
                suggested_delay: Some(Duration::from_secs(1)),
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx
            .service_provider
            .get_aws_apigatewayv2_client(aws_cfg)
            .await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        let api_id = self.api_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "API ID missing for mapping".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let domain_name = self.domain_name.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Domain name missing for mapping".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let stage = self
            .stage_name
            .clone()
            .unwrap_or_else(|| "$default".to_string());

        let mapping = client
            .create_api_mapping(
                &domain_name,
                CreateApiMappingRequest::builder()
                    .api_id(api_id.clone())
                    .stage(stage)
                    .build(),
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to create API mapping".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        self.api_mapping_id = mapping.api_mapping_id.clone();

        Ok(HandlerAction::Continue {
            state: AddingApiGatewayPermission,
            suggested_delay: Some(Duration::from_secs(1)),
        })
    }

    #[handler(
        state = CreatingRestApi,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_rest_api(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        if self.rest_api_id.is_some() {
            return Ok(HandlerAction::Continue {
                state: CreatingRestResource,
                suggested_delay: Some(Duration::from_secs(1)),
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx
            .service_provider
            .get_aws_apigateway_client(aws_cfg)
            .await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let api_tags = standard_resource_tags(ctx.resource_prefix, &worker_config.id);

        let api = client
            .create_rest_api(
                CreateRestApiRequest::builder()
                    .name(format!("{}-{}-api", ctx.resource_prefix, worker_config.id))
                    .endpoint_configuration(RestEndpointConfiguration {
                        types: vec!["REGIONAL".to_string()],
                    })
                    .tags(api_tags)
                    .build(),
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to create API Gateway REST API".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        let rest_api_id = api.id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::CloudPlatformError {
                message: "REST API ID not returned".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;
        let root_resource_id = api.root_resource_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::CloudPlatformError {
                message: "REST API root resource ID not returned".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        self.rest_api_id = Some(rest_api_id);
        self.rest_root_resource_id = Some(root_resource_id);

        Ok(HandlerAction::Continue {
            state: CreatingRestResource,
            suggested_delay: Some(Duration::from_secs(1)),
        })
    }

    #[handler(
        state = CreatingRestResource,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_rest_resource(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        if self.rest_proxy_resource_id.is_some() {
            return Ok(HandlerAction::Continue {
                state: CreatingRestMethods,
                suggested_delay: Some(Duration::from_secs(1)),
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx
            .service_provider
            .get_aws_apigateway_client(aws_cfg)
            .await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        let rest_api_id = self.rest_api_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "REST API ID missing for proxy resource".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;
        let root_resource_id = self.rest_root_resource_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "REST API root resource ID missing for proxy resource".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let resource = client
            .create_resource(
                &rest_api_id,
                &root_resource_id,
                CreateResourceRequest {
                    path_part: "{proxy+}".to_string(),
                },
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to create REST API proxy resource".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        let proxy_resource_id = resource.id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::CloudPlatformError {
                message: "REST API proxy resource ID not returned".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        self.rest_proxy_resource_id = Some(proxy_resource_id);

        Ok(HandlerAction::Continue {
            state: CreatingRestMethods,
            suggested_delay: Some(Duration::from_secs(1)),
        })
    }

    #[handler(
        state = CreatingRestMethods,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_rest_methods(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx
            .service_provider
            .get_aws_apigateway_client(aws_cfg)
            .await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        let rest_api_id = self.rest_api_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "REST API ID missing for methods".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;
        let root_resource_id = self.rest_root_resource_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "REST API root resource ID missing for methods".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;
        let proxy_resource_id = self.rest_proxy_resource_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "REST API proxy resource ID missing for methods".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;
        let function_arn = self.arn.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Worker ARN missing for REST integration".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let integration_uri = format!(
            "arn:aws:apigateway:{}:lambda:path/2021-11-15/functions/{}/response-streaming-invocations",
            aws_cfg.region, function_arn
        );

        // Both the root resource and `{proxy+}` need the ANY method so the REST
        // API catches every path, matching the V2 `$default` catch-all route.
        // put_integration overwrites idempotently on retry, but put_method
        // returns ConflictException once the method exists (which the client
        // maps to a *retryable* error) — so a retry after a mid-loop throttle
        // would loop to CreateFailed. Tolerate that conflict as success.
        for resource_id in [&root_resource_id, &proxy_resource_id] {
            if let Err(e) = client
                .put_method(
                    &rest_api_id,
                    resource_id,
                    "ANY",
                    PutMethodRequest {
                        authorization_type: "NONE".to_string(),
                    },
                )
                .await
            {
                if !is_remote_resource_conflict(&e) {
                    return Err(e.context(ErrorData::CloudPlatformError {
                        message: "Failed to put REST API method".to_string(),
                        resource_id: Some(worker_config.id.clone()),
                    }));
                }
            }

            client
                .put_integration(
                    &rest_api_id,
                    resource_id,
                    "ANY",
                    PutIntegrationRequest::builder()
                        .integration_type("AWS_PROXY".to_string())
                        .integration_http_method("POST".to_string())
                        .uri(integration_uri.clone())
                        .response_transfer_mode("STREAM".to_string())
                        .timeout_in_millis(900_000)
                        .build(),
                )
                .await
                .context(ErrorData::CloudPlatformError {
                    message: "Failed to put REST API streaming integration".to_string(),
                    resource_id: Some(worker_config.id.clone()),
                })?;
        }

        Ok(HandlerAction::Continue {
            state: CreatingRestDeployment,
            suggested_delay: Some(Duration::from_secs(1)),
        })
    }

    #[handler(
        state = CreatingRestDeployment,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_rest_deployment(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let aws_cfg = ctx.get_aws_config()?;

        let rest_api_id = self.rest_api_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "REST API ID missing for deployment".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let client = ctx
            .service_provider
            .get_aws_apigateway_client(aws_cfg)
            .await?;

        if self.rest_deployment_id.is_none() {
            let deployment = client
                .create_deployment(
                    &rest_api_id,
                    CreateDeploymentRequest {
                        stage_name: "prod".to_string(),
                    },
                )
                .await
                .context(ErrorData::CloudPlatformError {
                    message: "Failed to create REST API deployment".to_string(),
                    resource_id: Some(worker_config.id.clone()),
                })?;

            let deployment_id = deployment.id.clone().ok_or_else(|| {
                AlienError::new(ErrorData::CloudPlatformError {
                    message: "REST API deployment ID not returned".to_string(),
                    resource_id: Some(worker_config.id.clone()),
                })
            })?;

            self.rest_deployment_id = Some(deployment_id);
            self.stage_name = Some("prod".to_string());
        }

        // CreateDeployment takes no tags, so the stage it creates would sit outside
        // the deployment's tag boundary that every management grant is conditioned
        // on. Tagging runs outside the creation guard because it is idempotent and
        // a retry must reach it even once the deployment id is recorded.
        let region = &aws_cfg.region;
        client
            .tag_resource(
                &format!("arn:aws:apigateway:{region}::/restapis/{rest_api_id}/stages/prod"),
                standard_resource_tags(ctx.resource_prefix, &worker_config.id),
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to tag REST API stage".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        if self.fqdn.is_some() {
            Ok(HandlerAction::Continue {
                state: CreatingRestDomain,
                suggested_delay: Some(Duration::from_secs(1)),
            })
        } else {
            // Standalone mode: the REST default endpoint serves under /{stage},
            // unlike the V2 `$default` stage which serves at the domain root.
            if !verifier::is_protected(ctx) {
                self.url = Some(format!(
                    "https://{}.execute-api.{}.amazonaws.com/prod",
                    rest_api_id, aws_cfg.region
                ));
            }
            Ok(HandlerAction::Continue {
                state: AddingApiGatewayPermission,
                suggested_delay: Some(Duration::from_secs(1)),
            })
        }
    }

    #[handler(
        state = CreatingRestDomain,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_rest_domain(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        if self.load_balancer.is_some() {
            return Ok(HandlerAction::Continue {
                state: CreatingRestBasePathMapping,
                suggested_delay: Some(Duration::from_secs(1)),
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx
            .service_provider
            .get_aws_apigateway_client(aws_cfg)
            .await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        let fqdn = self.fqdn.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "FQDN missing for REST API domain".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let cert_arn = self.certificate_arn.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Certificate ARN missing for REST API domain".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let Some(tags) = self.domain_create_tags(ctx.resource_prefix, &worker_config.id) else {
            return Ok(HandlerAction::Continue {
                state: CreatingRestDomain,
                suggested_delay: None,
            });
        };
        let domain = match client
            .create_domain_name(
                CreateRestDomainNameRequest::builder()
                    .domain_name(fqdn.clone())
                    .regional_certificate_arn(cert_arn)
                    .endpoint_configuration(RestEndpointConfiguration {
                        types: vec!["REGIONAL".to_string()],
                    })
                    .security_policy("TLS_1_2".to_string())
                    .tags(tags.clone())
                    .build(),
            )
            .await
        {
            Ok(domain) => domain,
            Err(error) if is_remote_resource_conflict(&error) => {
                // Our own earlier attempt may have created it before its response was lost.
                match client.get_domain_name(&fqdn).await {
                    Ok(existing) if carries_tags(existing.tags.as_ref(), &tags) => existing,
                    Ok(_) => {
                        return Err(Self::foreign_domain_error(&fqdn, &worker_config.id, error))
                    }
                    Err(lookup)
                        if is_remote_not_found(&lookup) || is_remote_access_denied(&lookup) =>
                    {
                        return Err(Self::foreign_domain_error(&fqdn, &worker_config.id, error))
                    }
                    Err(lookup) => {
                        return Err(lookup.context(ErrorData::CloudPlatformError {
                            message: format!(
                            "Failed to look up REST API domain '{fqdn}' after a create conflict"
                        ),
                            resource_id: Some(worker_config.id.clone()),
                        }))
                    }
                }
            }
            Err(error) => {
                return Err(error.context(ErrorData::CloudPlatformError {
                    message: "Failed to create REST API domain name".to_string(),
                    resource_id: Some(worker_config.id.clone()),
                }))
            }
        };

        let endpoint = domain.regional_domain_name.clone().and_then(|dns_name| {
            let hosted_zone_id = domain.regional_hosted_zone_id.clone()?;
            Some(LoadBalancerEndpoint {
                dns_name,
                hosted_zone_id,
            })
        });

        self.domain_name = Some(fqdn);
        self.domain_confirmed = true;
        self.load_balancer = Some(LoadBalancerState { endpoint });

        Ok(HandlerAction::Continue {
            state: CreatingRestBasePathMapping,
            suggested_delay: Some(Duration::from_secs(1)),
        })
    }

    #[handler(
        state = CreatingRestBasePathMapping,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_rest_base_path_mapping(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        if self.rest_base_path.is_some() {
            return Ok(HandlerAction::Continue {
                state: AddingApiGatewayPermission,
                suggested_delay: Some(Duration::from_secs(1)),
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx
            .service_provider
            .get_aws_apigateway_client(aws_cfg)
            .await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        let rest_api_id = self.rest_api_id.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "REST API ID missing for base path mapping".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let domain_name = self.domain_name.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Domain name missing for base path mapping".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let stage = self
            .stage_name
            .clone()
            .unwrap_or_else(|| "prod".to_string());

        let mapping = client
            .create_base_path_mapping(
                &domain_name,
                CreateBasePathMappingRequest {
                    rest_api_id,
                    stage,
                    base_path: None,
                },
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to create REST API base path mapping".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        // The API reports the empty base path as the literal `(none)`, which is
        // also the key deletion must use.
        self.rest_base_path = Some(
            mapping
                .base_path
                .clone()
                .unwrap_or_else(|| "(none)".to_string()),
        );

        Ok(HandlerAction::Continue {
            state: AddingApiGatewayPermission,
            suggested_delay: Some(Duration::from_secs(1)),
        })
    }

    #[handler(
        state = AddingApiGatewayPermission,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn adding_api_gateway_permission(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &worker_config.id);

        // Without a source ARN the grant lets any API Gateway in any account
        // invoke this function, so scope it to whichever API fronts the worker.
        let api_id = self
            .rest_api_id
            .as_ref()
            .or(self.api_id.as_ref())
            .ok_or_else(|| {
                AlienError::new(ErrorData::ResourceConfigInvalid {
                    message: "API Gateway permission needs the API it fronts".to_string(),
                    resource_id: Some(worker_config.id.clone()),
                })
            })?;
        let request = AddPermissionRequest::builder()
            .statement_id("ApiGatewayInvoke".to_string())
            .action("lambda:InvokeFunction".to_string())
            .principal("apigateway.amazonaws.com".to_string())
            .source_arn(format!(
                "arn:aws:execute-api:{}:{}:{api_id}/*",
                aws_cfg.region, aws_cfg.account_id
            ))
            .build();
        // On a protected install the verifier checks this grant against the signed stack and
        // adds it.
        if let Some(statements) = verifier::protected_statements(ctx, &worker_config.id)? {
            let write = verifier::CloudWrite::AddPermission {
                function_name: aws_worker_name.clone(),
                request: verifier::CloudWrite::body(&request)?,
            };
            self.write_through_verifier(
                ctx,
                statements,
                &worker_config.id,
                &aws_worker_name,
                vec![write],
            )
            .await?;
        } else {
            client
                .add_permission(&aws_worker_name, request)
                .await
                .context(ErrorData::CloudPlatformError {
                    message: "Failed to add API Gateway permission".to_string(),
                    resource_id: Some(worker_config.id.clone()),
                })?;
        }

        if self.fqdn.is_some() {
            if self.uses_custom_domain {
                // Custom domain: readiness probe then done
                Ok(HandlerAction::Continue {
                    state: RunningReadinessProbe,
                    suggested_delay: None,
                })
            } else {
                // Platform-managed domain: wait for DNS propagation
                Ok(HandlerAction::Continue {
                    state: WaitingForDns,
                    suggested_delay: Some(Duration::from_secs(5)),
                })
            }
        } else {
            // Standalone mode: no custom domain, skip DNS and readiness probe
            Ok(HandlerAction::Continue {
                state: ApplyingResourcePermissions,
                suggested_delay: None,
            })
        }
    }

    #[handler(
        state = WaitingForDns,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn waiting_for_dns(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let metadata = ctx
            .deployment_config
            .domain_metadata
            .as_ref()
            .and_then(|meta| meta.resources.get(&worker_config.id));

        let status = metadata.map(|m| &m.dns_status);

        match status {
            Some(DnsRecordStatus::Active) => Ok(HandlerAction::Continue {
                state: RunningReadinessProbe,
                suggested_delay: None,
            }),
            Some(DnsRecordStatus::Failed) => {
                let fqdn = metadata.map(|m| m.fqdn.as_str()).unwrap_or("unknown");
                let detail = metadata
                    .and_then(|m| m.dns_error.as_deref())
                    .unwrap_or("unknown error");
                Err(AlienError::new(ErrorData::CloudPlatformError {
                    message: format!("DNS record creation failed for {fqdn}: {detail}"),
                    resource_id: Some(worker_config.id.clone()),
                }))
            }
            _ => Ok(HandlerAction::Stay {
                max_times: Some(60),
                suggested_delay: Some(Duration::from_secs(5)),
            }),
        }
    }

    #[handler(
        state = RunningReadinessProbe,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn running_readiness_probe(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        // Only run readiness probe if configured and we have a URL (for public workers)
        if worker_config.readiness_probe.is_some() && !worker_config.public_endpoints.is_empty() {
            if let Some(url) = &self.url {
                let dns_override = readiness_probe_dns_override(
                    url,
                    self.fqdn.as_deref(),
                    self.load_balancer.as_ref(),
                );

                match run_readiness_probe_with_dns_override(ctx, url, dns_override).await {
                    Ok(()) => {
                        // Probe succeeded, proceed to Ready
                    }
                    Err(_) => {
                        // Probe failed, let the framework handle retries
                        return Ok(HandlerAction::Stay {
                            max_times: Some(READINESS_PROBE_MAX_ATTEMPTS),
                            suggested_delay: Some(Duration::from_secs(5)),
                        });
                    }
                }
            }
        }

        // Either no readiness probe needed, or probe succeeded - proceed to ApplyingResourcePermissions
        Ok(HandlerAction::Continue {
            state: ApplyingResourcePermissions,
            suggested_delay: None,
        })
    }

    #[handler(
        state = ApplyingResourcePermissions,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn applying_resource_permissions(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let config = ctx.desired_resource_config::<Worker>()?;

        info!(worker=%config.id, "Applying resource-scoped permissions for Lambda worker");

        // Apply resource-scoped permissions from the stack using the centralized helper.
        // This handles wildcard ("*") permissions and management SA permissions.
        if let Some(worker_name) = &self
            .arn
            .as_ref()
            .and_then(|arn| arn.split(':').last().map(|s| s.to_string()))
        {
            use crate::core::ResourcePermissionsHelper;
            ResourcePermissionsHelper::apply_aws_resource_scoped_permissions(
                ctx,
                &config.id,
                &worker_name,
                "worker",
            )
            .await?;
        }

        info!(worker=%config.id, "Successfully applied resource-scoped permissions");

        Ok(HandlerAction::Continue {
            state: UpdatingEnvVarsWithSelfBinding,
            suggested_delay: None,
        })
    }

    #[handler(
        state = UpdatingEnvVarsWithSelfBinding,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn updating_env_vars_with_self_binding(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let config = ctx.desired_resource_config::<Worker>()?;
        self.ensure_batch_queue_visibility(ctx, &config, false)
            .await?;

        // Skip this step if the worker doesn't have public ingress
        // For private workers, the initial env vars already have complete self-binding
        // (no URL to add later).
        if config.public_endpoints.is_empty() {
            info!(worker=%config.id, "Skipping env var update - no public URL to add");
            return Ok(HandlerAction::Continue {
                state: CreatingEventSourceMappings,
                suggested_delay: None,
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &config.id);

        // Now that we have the URL, update the environment variables
        // with the complete self-binding information including the URL
        let final_env_vars = self
            .prepare_environment_variables(
                &config.environment,
                &config.links,
                ctx,
                &aws_worker_name,
            )
            .await?;

        let lambda_environment = if !final_env_vars.is_empty() {
            Some(Environment::builder().variables(final_env_vars).build())
        } else {
            None
        };

        // Get the ServiceAccount for this worker's permission profile
        let service_account_id = format!("{}-sa", config.get_permissions());
        let service_account_ref = ResourceRef::new(
            alien_core::ServiceAccount::RESOURCE_TYPE,
            service_account_id.to_string(),
        );
        let service_account_state = ctx
            .require_dependency::<crate::service_account::AwsServiceAccountController>(
                &service_account_ref,
            )?;
        let role_arn = service_account_state
            .role_arn
            .as_deref()
            .ok_or_else(|| {
                AlienError::new(ErrorData::DependencyNotReady {
                    resource_id: config.id().to_string(),
                    dependency_id: service_account_id.to_string(),
                })
            })?
            .to_string();

        // Get VPC configuration if a Network resource exists
        let vpc_config = linked_containers::vpc_config(ctx, self.get_vpc_config(ctx)?).await?;

        let request = UpdateFunctionConfigurationRequest::builder()
            .role(role_arn)
            .timeout(config.timeout_seconds as i32)
            .memory_size(config.memory_mb as i32)
            .maybe_environment(lambda_environment)
            .maybe_vpc_config(vpc_config)
            .build();

        let arn = self.arn.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Worker ARN not available for env var update".to_string(),
                resource_id: Some(config.id.clone()),
            })
        })?;

        // On a protected install the verifier checks this very request and sends it.
        if let Some(statements) = verifier::protected_statements(ctx, &config.id)? {
            let write = verifier::CloudWrite::UpdateFunctionConfiguration {
                function_name: aws_worker_name.clone(),
                request: verifier::CloudWrite::body(&request)?,
            };
            self.write_through_verifier(ctx, statements, &config.id, &aws_worker_name, vec![write])
                .await?;
        } else {
            client
                .update_function_configuration(arn, request)
                .await
                .context(ErrorData::CloudPlatformError {
                    message: "Failed to update Lambda worker configuration with self-binding"
                        .to_string(),
                    resource_id: Some(config.id.clone()),
                })?;
        }

        info!(worker=%config.id, "Successfully updated environment variables with complete self-binding");

        Ok(HandlerAction::Continue {
            state: CreatingEventSourceMappings,
            suggested_delay: Some(Duration::from_secs(2)),
        })
    }

    #[handler(
        state = CreatingEventSourceMappings,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_event_source_mappings(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let config = ctx.desired_resource_config::<Worker>()?;
        let aws_cfg = ctx.get_aws_config()?;

        // Validation: Only allow at most one queue trigger per worker (non-retriable error)
        let queue_trigger_count = config
            .triggers
            .iter()
            .filter(|trigger| matches!(trigger, alien_core::WorkerTrigger::Queue { .. }))
            .count();

        if queue_trigger_count > 1 {
            return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                message: format!(
                    "Worker '{}' has {} queue triggers, but only one queue trigger per worker is currently supported",
                    config.id, queue_trigger_count
                ),
                resource_id: Some(config.id.clone()),
            }));
        }

        // Linear flow principle: Always perform this state. Create mappings for ALL queue triggers
        let mut created_any = false;
        for trigger in &config.triggers {
            if let alien_core::WorkerTrigger::Queue { queue, .. } = trigger {
                info!(worker=%config.id, queue=%queue.id, "Creating SQS event source mapping");
                self.create_queue_event_source_mapping(ctx, aws_cfg, &config, queue)
                    .await?;
                created_any = true;
            }
        }
        if !created_any {
            info!(worker=%config.id, "No queue triggers found, skipping event source mapping creation");
        }

        // Handle storage triggers: configure S3 bucket notifications to invoke this Lambda
        let worker_name = self.worker_name.as_deref().unwrap_or("unknown");
        let function_arn = self.arn.as_deref().unwrap_or("unknown");

        for trigger in &config.triggers {
            if let alien_core::WorkerTrigger::Storage {
                storage: storage_ref,
                events,
            } = trigger
            {
                info!(worker=%config.id, storage=%storage_ref.id, "Configuring S3 storage trigger");

                // Get storage controller to access bucket name
                let storage_controller =
                    ctx.require_dependency::<crate::storage::AwsStorageController>(storage_ref)?;
                let bucket_name = storage_controller.bucket_name.as_deref().ok_or_else(|| {
                    AlienError::new(ErrorData::DependencyNotReady {
                        resource_id: config.id.clone(),
                        dependency_id: storage_ref.id.clone(),
                    })
                })?;

                // Add Lambda permission for S3 to invoke this worker
                let statement_id = format!("{}-s3-{}", worker_name, storage_ref.id);
                let permission_request = AddPermissionRequest::builder()
                    .statement_id(statement_id.clone())
                    .action("lambda:InvokeFunction".to_string())
                    .principal("s3.amazonaws.com".to_string())
                    .source_arn(format!("arn:aws:s3:::{}", bucket_name))
                    .source_account(ctx.get_aws_config()?.account_id.clone())
                    .build();
                // On a protected install the verifier checks this grant against the signed stack
                // and adds it.
                if let Some(statements) = verifier::protected_statements(ctx, &config.id)? {
                    let write = verifier::CloudWrite::AddPermission {
                        function_name: worker_name.to_string(),
                        request: verifier::CloudWrite::body(&permission_request)?,
                    };
                    self.write_through_verifier(
                        ctx,
                        statements,
                        &config.id,
                        worker_name,
                        vec![write],
                    )
                    .await?;
                } else {
                    let lambda_client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;

                    match lambda_client
                        .add_permission(worker_name, permission_request)
                        .await
                    {
                        Ok(_) => {}
                        Err(e) if is_remote_resource_conflict(&e) => {
                            info!(
                                worker=%config.id,
                                statement_id=%statement_id,
                                "S3 invoke permission already exists; treating as created"
                            );
                        }
                        Err(e) => {
                            return Err(e.context(ErrorData::CloudPlatformError {
                                message: format!(
                                    "Failed to add S3 invoke permission for storage '{}'",
                                    storage_ref.id
                                ),
                                resource_id: Some(config.id.clone()),
                            }));
                        }
                    }
                }

                // Get current notification config and merge in new Lambda config
                let s3_client = ctx.service_provider.get_aws_s3_client(aws_cfg).await?;
                let mut notification_config = s3_client
                    .get_bucket_notification_configuration(bucket_name)
                    .await
                    .context(ErrorData::CloudPlatformError {
                        message: format!(
                            "Failed to get notification configuration for bucket '{}'",
                            bucket_name
                        ),
                        resource_id: Some(config.id.clone()),
                    })?;

                // Map alien event types to S3 event types
                let s3_events = alien_core::storage_notifications::aws_trigger_events(events);

                replace_lambda_notification_config(
                    &mut notification_config,
                    LambdaFunctionConfiguration {
                        id: Some(statement_id.clone()),
                        lambda_function_arn: function_arn.to_string(),
                        events: s3_events,
                        filter: None,
                    },
                );

                self.put_storage_trigger_notification(
                    ctx,
                    &config.id,
                    &storage_ref.id,
                    bucket_name,
                    &notification_config,
                    false,
                )
                .await?;

                if !self.s3_permission_statement_ids.contains(&statement_id) {
                    self.s3_permission_statement_ids.push(statement_id.clone());
                }
                info!(
                    worker=%config.id,
                    storage=%storage_ref.id,
                    bucket=%bucket_name,
                    statement_id=%statement_id,
                    "S3 storage trigger configured"
                );
            }
        }

        // Continue to schedule trigger creation (linear flow)
        Ok(HandlerAction::Continue {
            state: CreatingScheduleTriggers,
            suggested_delay: None,
        })
    }

    #[handler(
        state = CreatingScheduleTriggers,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_schedule_triggers(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let config = ctx.desired_resource_config::<Worker>()?;
        let aws_cfg = ctx.get_aws_config()?;

        let worker_name = self.worker_name.as_deref().unwrap_or("unknown");
        let function_arn = self.arn.as_deref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Worker ARN not available for schedule trigger".to_string(),
                resource_id: Some(config.id.clone()),
            })
        })?;

        for (index, trigger) in config.triggers.iter().enumerate() {
            if let alien_core::WorkerTrigger::Schedule { cron } = trigger {
                info!(worker=%config.id, cron=%cron, index=%index, "Creating EventBridge schedule trigger");

                let rule_name = format!("{}-cron-{}", worker_name, index);

                // Convert standard 5-field cron to EventBridge format
                let schedule_expression =
                    crate::worker::crontab_to_eventbridge::crontab_to_eventbridge(cron).map_err(
                        |e| {
                            AlienError::new(ErrorData::ResourceConfigInvalid {
                                message: format!("Invalid cron expression '{}': {}", cron, e),
                                resource_id: Some(config.id.clone()),
                            })
                        },
                    )?;

                // Create EventBridge rule
                let eventbridge_client = ctx
                    .service_provider
                    .get_aws_eventbridge_client(aws_cfg)
                    .await?;

                let rule_response = eventbridge_client
                    .put_rule(PutRuleRequest {
                        name: rule_name.clone(),
                        schedule_expression,
                        state: Some("ENABLED".to_string()),
                        description: Some(format!("Schedule trigger for worker '{}'", config.id)),
                        tags: Some(eventbridge_tags(ctx.resource_prefix, &config.id)),
                    })
                    .await
                    .context(ErrorData::CloudPlatformError {
                        message: format!("Failed to create EventBridge rule '{}'", rule_name),
                        resource_id: Some(config.id.clone()),
                    })?;

                // Recorded before its target exists, so a delete after a failed PutTargets
                // still removes the rule.
                if !self.eventbridge_rule_names.contains(&rule_name) {
                    self.eventbridge_rule_names.push(rule_name.clone());
                }
                let rule_arn = rule_response.rule_arn.unwrap_or_default();

                // Add Lambda permission for EventBridge
                let statement_id = format!("{}-eb-{}", worker_name, index);
                let permission_request = AddPermissionRequest::builder()
                    .statement_id(statement_id.clone())
                    .action("lambda:InvokeFunction".to_string())
                    .principal("events.amazonaws.com".to_string())
                    .source_arn(rule_arn)
                    .build();
                // On a protected install the verifier checks this grant against the signed stack
                // and adds it.
                if let Some(statements) = verifier::protected_statements(ctx, &config.id)? {
                    let write = verifier::CloudWrite::AddPermission {
                        function_name: worker_name.to_string(),
                        request: verifier::CloudWrite::body(&permission_request)?,
                    };
                    self.write_through_verifier(
                        ctx,
                        statements,
                        &config.id,
                        worker_name,
                        vec![write],
                    )
                    .await?;
                } else {
                    let lambda_client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;

                    match lambda_client
                        .add_permission(worker_name, permission_request)
                        .await
                    {
                        Ok(_) => {}
                        Err(e) if is_remote_resource_conflict(&e) => {
                            info!(
                                worker=%config.id,
                                statement_id=%statement_id,
                                "EventBridge invoke permission already exists; treating as created"
                            );
                        }
                        Err(e) => {
                            return Err(e.context(ErrorData::CloudPlatformError {
                                message: format!(
                                    "Failed to add EventBridge invoke permission for rule '{}'",
                                    rule_name
                                ),
                                resource_id: Some(config.id.clone()),
                            }));
                        }
                    }
                }

                // Add Lambda as the target of the rule
                self.put_schedule_target(ctx, &config.id, &rule_name, function_arn)
                    .await?;

                if !self
                    .eventbridge_permission_statement_ids
                    .contains(&statement_id)
                {
                    self.eventbridge_permission_statement_ids
                        .push(statement_id.clone());
                }
                info!(
                    worker=%config.id,
                    rule_name=%rule_name,
                    statement_id=%statement_id,
                    "EventBridge schedule trigger created"
                );
            }
        }

        // Continue to concurrency configuration (linear flow)
        Ok(HandlerAction::Continue {
            state: SettingConcurrency,
            suggested_delay: None,
        })
    }

    #[handler(
        state = SettingConcurrency,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn setting_concurrency(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let config = ctx.desired_resource_config::<Worker>()?;
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &config.id);

        if let (Some(limit), Some(statements)) = (
            config.concurrency_limit,
            verifier::protected_statements(ctx, &config.id)?,
        ) {
            let write = verifier::CloudWrite::PutFunctionConcurrency {
                function_name: aws_worker_name.clone(),
                reserved_concurrent_executions: limit,
            };
            self.write_through_verifier(ctx, statements, &config.id, &aws_worker_name, vec![write])
                .await?;
        } else if let Some(limit) = config.concurrency_limit {
            info!(worker=%config.id, limit=%limit, "Setting reserved concurrency on worker");
            client
                .put_function_concurrency(&aws_worker_name, limit)
                .await
                .map_err(|error| lambda_concurrency_error(error, &aws_cfg.region))
                .context(ErrorData::CloudPlatformError {
                    message: "Failed to set worker reserved concurrency".to_string(),
                    resource_id: Some(config.id.clone()),
                })?;
        } else {
            debug!(worker=%config.id, "No concurrency limit configured, skipping");
        }

        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: None,
        })
    }

    // ─────────────── READY STATE ────────────────────────────────
    #[handler(
        state = Ready,
        on_failure = RefreshFailed,
        status = ResourceStatus::Running,
    )]
    async fn ready(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &worker_config.id);

        // Heartbeat check: verify worker still exists and is in correct state
        let function_info = client
            .get_function_configuration(&aws_worker_name, None)
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to get worker configuration during heartbeat check".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        // Verify worker is in active state - drift is non-retryable
        if function_info.state.as_deref() != Some("Active") {
            return Err(AlienError::new(ErrorData::ResourceDrift {
                resource_id: worker_config.id.clone(),
                message: format!(
                    "Worker state is '{}', expected 'Active'",
                    function_info.state.as_deref().unwrap_or("unknown")
                ),
            }));
        }

        // Sets the retention of a group made by earlier code or under a role that was denied.
        if self.log_retention_days != Some(AWS_LOG_RETENTION_DAYS)
            && (self.log_group_denial.is_none()
                || log_retention_retry_due(&aws_worker_name, Utc::now()))
        {
            // A role without the log grants is recorded and warned about, not an error.
            self.ensure_log_group(ctx, aws_cfg, &aws_worker_name, &worker_config.id)
                .await
                .context(ErrorData::CloudPlatformError {
                    message:
                        "Failed to set the worker log group's retention during heartbeat check"
                            .to_string(),
                    resource_id: Some(worker_config.id.clone()),
                })?;
        }

        emit_aws_lambda_worker_heartbeat(
            ctx,
            &worker_config,
            &aws_worker_name,
            &function_info,
            log_retention_issue(&aws_worker_name, self.log_group_denial.as_deref()),
        );

        self.renew_certificate(ctx).await?;

        // A linked resource can change what its binding publishes without this worker being
        // updated: a sandbox promoting a rebuilt image version after this worker rendered, or a
        // re-registration. Compare the bindings rendered now with the ones Lambda runs, and
        // refresh only when they differ.
        // On a protected install the verifier renders the bindings; what it wrote is checked
        // against the signed release, not against management's rendering.
        if ctx.deployment_config.stack_settings.signing.is_none()
            && binding_check_due(&aws_worker_name, Utc::now())
        {
            if let Some(expected) = self.linked_binding_environment(ctx, &worker_config).await? {
                // The comparison is optional to the heartbeat: a throttled or failed read skips
                // it until the next window instead of failing a healthy worker.
                match client.get_function_environment(&aws_worker_name).await {
                    Ok(live) => {
                        let drifted = linked_bindings::drifted_bindings(&expected, &live);
                        if !drifted.is_empty() {
                            // Names only: binding values can carry secrets.
                            info!(
                                worker = %worker_config.id,
                                variables = ?drifted,
                                reason = "linked binding drift",
                                "Refreshing the worker's linked bindings"
                            );
                            return Ok(HandlerAction::Continue {
                                state: RefreshingLinkedBindings,
                                suggested_delay: None,
                            });
                        }
                    }
                    Err(error) => {
                        warn!(
                            worker = %worker_config.id,
                            code = %error.code,
                            "Skipped the linked binding comparison; it runs again in the next window"
                        );
                    }
                }
            }
        }

        debug!(name = %worker_config.id, "Heartbeat check passed");
        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: Some(Duration::from_secs(30)),
        })
    }

    /// Re-renders the environment with the linked bindings as they are now and applies it. Only
    /// the environment changes; the worker's configuration is unchanged. The worker reports
    /// Updating meanwhile, so the planner waits for the refresh before starting an update (which
    /// only begins from Ready) and dependents wait for the binding to settle.
    #[handler(
        state = RefreshingLinkedBindings,
        on_failure = RefreshFailed,
        status = ResourceStatus::Updating,
    )]
    async fn refreshing_linked_bindings(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &worker_config.id);
        let environment = self
            .prepare_environment_variables(
                &worker_config.environment,
                &worker_config.links,
                ctx,
                &aws_worker_name,
            )
            .await?;
        let arn = self.arn.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Worker ARN not available for a binding refresh".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;
        let request = UpdateFunctionConfigurationRequest::builder()
            .environment(Environment::builder().variables(environment).build())
            .build();
        let leaving = Self::sandbox_versions_leaving(
            client.as_ref(),
            &aws_worker_name,
            request.environment.as_ref(),
        )
        .await?;
        // Recorded before the write: a write that lands and then errors must not lose the
        // protection. Pending is protected, and if the write failed the version is still live.
        self.note_replaced_sandbox_versions(leaving);
        client
            .update_function_configuration(&arn, request)
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to refresh the worker's linked bindings".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;
        self.wait_for_lambda_started_at = None;
        Ok(HandlerAction::Continue {
            state: RefreshingLinkedBindingsWaitForActive,
            suggested_delay: Some(Duration::from_secs(3)),
        })
    }

    #[handler(
        state = RefreshingLinkedBindingsWaitForActive,
        on_failure = RefreshFailed,
        status = ResourceStatus::Updating,
    )]
    async fn refreshing_linked_bindings_wait_for_active(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &worker_config.id);
        let result = client
            .get_function_configuration(&aws_worker_name, None)
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to read the worker after a binding refresh".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;
        if let Some(stay) = self.poll_lambda_wait(
            ctx,
            &result,
            &worker_config.id,
            "Lambda linked binding refresh",
        )? {
            return Ok(stay);
        }
        self.settle_replaced_sandbox_versions(Utc::now());
        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: None,
        })
    }

    // ─────────────── UPDATE FLOW ──────────────────────────────
    #[flow_entry(Update, from = [Ready, RefreshFailed])]
    #[handler(
        state = UpdateImportingCertificate,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_importing_certificate(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        // A worker created while the management role could not manage its
        // log group gets the retention period once setup grants it.
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &worker_config.id);
        self.ensure_log_group(
            ctx,
            ctx.get_aws_config()?,
            &aws_worker_name,
            &worker_config.id,
        )
        .await?;

        self.renew_certificate(ctx).await?;
        Ok(HandlerAction::Continue {
            state: UpdateCodeStart,
            suggested_delay: None,
        })
    }

    #[handler(
        state = UpdateCodeStart,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_code_start(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        // Older heartbeats entered this update state after installing a certificate,
        // even though the executor had never planned an update for this worker.
        if self.certificate_arn.is_some()
            && self.certificate_issued_at.is_some()
            && ctx
                .state
                .resources
                .get(ctx.desired_config.id())
                .is_some_and(|resource| resource.previous_config.is_none())
        {
            return Ok(HandlerAction::Continue {
                state: Ready,
                suggested_delay: Some(Duration::from_secs(30)),
            });
        }

        let current_config = ctx.desired_resource_config::<Worker>()?;
        let previous_config = ctx.previous_resource_config::<Worker>()?;
        self.ensure_batch_queue_visibility(ctx, &current_config, false)
            .await?;
        // On a protected install the code goes to the verifier with the rest of the update, in
        // one request (UpdateConfigStart).
        let protected = verifier::protected_statements(ctx, &current_config.id)?.is_some();
        let code_changed = current_config.code != previous_config.code;

        // UpdateCodeStart only handles code updates if needed
        if code_changed && !protected {
            let aws_cfg = ctx.get_aws_config()?;
            let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
            let image_uri = match self
                .checked_function_image_uri(ctx, &current_config, UpdateCodeStart)
                .await?
            {
                CheckedImage::Ready(uri) => uri,
                CheckedImage::Waiting(wait) => return Ok(wait),
            };

            let request = UpdateFunctionCodeRequest::builder()
                .image_uri(image_uri)
                .publish(true)
                .build();

            let arn = self.arn.as_ref().ok_or_else(|| {
                AlienError::new(ErrorData::ResourceConfigInvalid {
                    message: "Worker ARN not available for code update".to_string(),
                    resource_id: Some(current_config.id.clone()),
                })
            })?;

            client.update_function_code(arn, request).await.context(
                ErrorData::CloudPlatformError {
                    message: "Failed to update Lambda worker code".to_string(),
                    resource_id: Some(current_config.id.clone()),
                },
            )?;
        }

        // Always transition to wait for code update (even if no code change) - linear flow
        self.wait_for_lambda_started_at = None;
        Ok(HandlerAction::Continue {
            state: UpdateCodeWaitForActive,
            suggested_delay: Some(Duration::from_secs(3)),
        })
    }

    #[handler(
        state = UpdateCodeWaitForActive,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_code_wait_for_active(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let current_config = ctx.desired_resource_config::<Worker>()?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &current_config.id);
        let arn = self.arn.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Worker ARN not available for code status check".to_string(),
                resource_id: Some(aws_worker_name.clone()),
            })
        })?;
        let result = client.get_function_configuration(arn, None).await.context(
            ErrorData::CloudPlatformError {
                message: "Failed to get worker configuration for code update".to_string(),
                resource_id: Some(aws_worker_name.clone()),
            },
        )?;

        if let Some(stay) =
            self.poll_lambda_wait(ctx, &result, &current_config.id, "Lambda code update")?
        {
            return Ok(stay);
        }
        // Always proceed to config update phase - linear flow
        Ok(HandlerAction::Continue {
            state: UpdateConfigStart,
            suggested_delay: None,
        })
    }

    #[handler(
        state = UpdateConfigStart,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_config_start(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let current_config = ctx.desired_resource_config::<Worker>()?;
        let previous_config = ctx.previous_resource_config::<Worker>()?;
        self.ensure_batch_queue_visibility(ctx, &current_config, false)
            .await?;
        // On a protected install a newly signed config changes the env too.
        let config_changed = verifier::statements_changed(ctx, self.applied_config.as_deref())?
            || current_config.permissions != previous_config.permissions
            || current_config.memory_mb != previous_config.memory_mb
            || current_config.timeout_seconds != previous_config.timeout_seconds
            || current_config.environment != previous_config.environment
            || current_config.links != previous_config.links
            || (current_config.triggers != previous_config.triggers
                && (current_config.has_queue_batches() || previous_config.has_queue_batches()));

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &current_config.id);

        // An update whose own configuration is unchanged (new code, or a dependency's update)
        // still re-renders the linked bindings: they may have moved since this worker rendered.
        let needs_configuration = if !config_changed {
            let bindings_drifted = match self
                .linked_binding_environment(ctx, &current_config)
                .await?
            {
                Some(expected) => {
                    let live = client
                        .get_function_environment(&aws_worker_name)
                        .await
                        .context(ErrorData::CloudPlatformError {
                            message: "Failed to read the worker environment for an update"
                                .to_string(),
                            resource_id: Some(current_config.id.clone()),
                        })?;
                    !linked_bindings::drifted_bindings(&expected, &live).is_empty()
                }
                None if current_config.runtime_binding_links().is_empty() => false,
                // A linked resource is still in its own flow; wait for the value it settles on.
                None => {
                    return Err(AlienError::new(ErrorData::DependencyNotReady {
                        resource_id: current_config.id.clone(),
                        dependency_id: linked_bindings::unsettled_link(
                            ctx,
                            &current_config.runtime_binding_links(),
                        )
                        .map(|link| link.id().to_string())
                        .unwrap_or_default(),
                    }))
                }
            };
            if bindings_drifted {
                info!(
                    worker = %current_config.id,
                    reason = "linked binding drift",
                    "Re-rendering the worker's linked bindings during its update"
                );
            }
            bindings_drifted
        } else {
            true
        };
        let request = if needs_configuration {
            Some(
                self.configuration_update(ctx, &current_config, &aws_worker_name)
                    .await?,
            )
        } else {
            None
        };
        let leaving = match &request {
            Some(request) => {
                Self::sandbox_versions_leaving(
                    client.as_ref(),
                    &aws_worker_name,
                    request.environment.as_ref(),
                )
                .await?
            }
            None => Vec::new(),
        };
        // Recorded before any write: one that lands and then errors (or whose follow-up write
        // fails) must not lose the protection. Pending is protected, and if nothing landed the
        // version is still live.
        self.note_replaced_sandbox_versions(leaving);

        // On a protected install all of the update's writes go to the verifier in one request,
        // which it checks in full before it sends any: a refusal leaves the function on the
        // previous release's code and configuration alike.
        if let Some(statements) = verifier::protected_statements(ctx, &current_config.id)? {
            let mut writes = Vec::new();
            if current_config.code != previous_config.code {
                // A published version would carry the new image with the previous release's
                // configuration until the write after this one lands.
                let image_uri = match self
                    .checked_function_image_uri(ctx, &current_config, UpdateConfigStart)
                    .await?
                {
                    CheckedImage::Ready(uri) => uri,
                    CheckedImage::Waiting(wait) => return Ok(wait),
                };
                let code = UpdateFunctionCodeRequest::builder()
                    .image_uri(image_uri)
                    .publish(false)
                    .build();
                writes.push(verifier::CloudWrite::UpdateFunctionCode {
                    function_name: aws_worker_name.clone(),
                    request: verifier::CloudWrite::body(&code)?,
                });
            }
            if let Some(request) = &request {
                writes.push(verifier::CloudWrite::UpdateFunctionConfiguration {
                    function_name: aws_worker_name.clone(),
                    request: verifier::CloudWrite::body(request)?,
                });
            }
            if current_config.concurrency_limit != previous_config.concurrency_limit {
                writes.push(concurrency_write(
                    &aws_worker_name,
                    current_config.concurrency_limit,
                ));
            }
            if !writes.is_empty() {
                self.write_through_verifier(
                    ctx,
                    statements,
                    &current_config.id,
                    &aws_worker_name,
                    writes,
                )
                .await?;
            }
            if request.is_some() {
                self.applied_config = verifier::statements_digest(ctx)?;
            }
        } else if let Some(request) = request {
            let arn = self.arn.as_ref().ok_or_else(|| {
                AlienError::new(ErrorData::ResourceConfigInvalid {
                    message: "Worker ARN not available for config update".to_string(),
                    resource_id: Some(current_config.id.clone()),
                })
            })?;
            client
                .update_function_configuration(arn, request)
                .await
                .context(ErrorData::CloudPlatformError {
                    message: "Failed to update Lambda worker configuration".to_string(),
                    resource_id: Some(current_config.id.clone()),
                })?;
        }

        // Always transition to wait state - linear flow
        self.wait_for_lambda_started_at = None;
        Ok(HandlerAction::Continue {
            state: UpdateConfigWaitForActive,
            suggested_delay: needs_configuration.then(|| Duration::from_secs(3)),
        })
    }

    #[handler(
        state = UpdateConfigWaitForActive,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_config_wait_for_active(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let current_config = ctx.desired_resource_config::<Worker>()?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &current_config.id);
        let arn = self.arn.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Worker ARN not available for config status check".to_string(),
                resource_id: Some(aws_worker_name.clone()),
            })
        })?;
        let result = client.get_function_configuration(arn, None).await.context(
            ErrorData::CloudPlatformError {
                message: "Failed to get worker configuration for config update".to_string(),
                resource_id: Some(aws_worker_name.clone()),
            },
        )?;

        if let Some(stay) = self.poll_lambda_wait(
            ctx,
            &result,
            &current_config.id,
            "Lambda configuration update",
        )? {
            return Ok(stay);
        }
        self.settle_replaced_sandbox_versions(Utc::now());
        Ok(HandlerAction::Continue {
            state: UpdateEnsuringPublicExposure,
            suggested_delay: None,
        })
    }

    #[handler(
        state = UpdateEnsuringPublicExposure,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_ensuring_public_exposure(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let current_config = ctx.desired_resource_config::<Worker>()?;
        let previous_config = ctx.previous_resource_config::<Worker>()?;

        if current_config.public_endpoints.is_empty() {
            return Ok(HandlerAction::Continue {
                state: UpdateRunningReadinessProbe,
                suggested_delay: None,
            });
        }

        if previous_config.public_endpoints.is_empty()
            && self.api_id.is_none()
            && self.rest_api_id.is_none()
        {
            self.url = None;
        }

        let has_domain_info = self.ensure_domain_info(ctx, &current_config)?;
        if self.api_id.is_some() || self.rest_api_id.is_some() {
            return Ok(HandlerAction::Continue {
                state: UpdateRunningReadinessProbe,
                suggested_delay: None,
            });
        }

        let next_state = if has_domain_info {
            UpdateWaitingForCertificate
        } else if worker_wants_streaming(&current_config) {
            UpdateCreatingRestApi
        } else {
            UpdateCreatingApiGateway
        };

        Ok(HandlerAction::Continue {
            state: next_state,
            suggested_delay: Some(Duration::from_secs(2)),
        })
    }

    #[handler(
        state = UpdateWaitingForCertificate,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_waiting_for_certificate(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.waiting_for_certificate(ctx).await? {
            HandlerAction::Continue {
                state: ImportingCertificate,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateImportingInitialCertificate,
                suggested_delay,
            }),
            HandlerAction::Continue {
                state: CreatingApiGateway,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingApiGateway,
                suggested_delay,
            }),
            HandlerAction::Continue {
                state: CreatingRestApi,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingRestApi,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "waiting_for_certificate",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateImportingInitialCertificate,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_importing_initial_certificate(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.importing_certificate(ctx).await? {
            HandlerAction::Continue {
                state: ImportingCertificate,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateImportingInitialCertificate,
                suggested_delay,
            }),
            HandlerAction::Continue {
                state: CreatingApiGateway,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingApiGateway,
                suggested_delay,
            }),
            HandlerAction::Continue {
                state: CreatingRestApi,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingRestApi,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "importing_certificate",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateCreatingApiGateway,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_creating_api_gateway(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.creating_api_gateway(ctx).await? {
            HandlerAction::Continue {
                state: CreatingApiIntegration,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingApiIntegration,
                suggested_delay,
            }),
            // Reached when a worker with no endpoint yet reruns this state and
            // now wants streaming: creating_api_gateway reroutes to REST V1.
            HandlerAction::Continue {
                state: CreatingRestApi,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingRestApi,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "creating_api_gateway",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateCreatingApiIntegration,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_creating_api_integration(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.creating_api_integration(ctx).await? {
            HandlerAction::Continue {
                state: CreatingApiRoute,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingApiRoute,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "creating_api_integration",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateCreatingApiRoute,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_creating_api_route(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.creating_api_route(ctx).await? {
            HandlerAction::Continue {
                state: CreatingApiStage,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingApiStage,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "creating_api_route",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateCreatingApiStage,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_creating_api_stage(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.creating_api_stage(ctx).await? {
            HandlerAction::Continue {
                state: CreatingApiDomain,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingApiDomain,
                suggested_delay,
            }),
            HandlerAction::Continue {
                state: AddingApiGatewayPermission,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateAddingApiGatewayPermission,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "creating_api_stage",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateCreatingApiDomain,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_creating_api_domain(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.creating_api_domain(ctx).await? {
            HandlerAction::Continue {
                state: CreatingApiMapping,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingApiMapping,
                suggested_delay,
            }),
            HandlerAction::Continue {
                state: CreatingApiDomain,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingApiDomain,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "creating_api_domain",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateCreatingApiMapping,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_creating_api_mapping(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.creating_api_mapping(ctx).await? {
            HandlerAction::Continue {
                state: AddingApiGatewayPermission,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateAddingApiGatewayPermission,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "creating_api_mapping",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateCreatingRestApi,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_creating_rest_api(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.creating_rest_api(ctx).await? {
            HandlerAction::Continue {
                state: CreatingRestResource,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingRestResource,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "creating_rest_api",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateCreatingRestResource,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_creating_rest_resource(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.creating_rest_resource(ctx).await? {
            HandlerAction::Continue {
                state: CreatingRestMethods,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingRestMethods,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "creating_rest_resource",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateCreatingRestMethods,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_creating_rest_methods(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.creating_rest_methods(ctx).await? {
            HandlerAction::Continue {
                state: CreatingRestDeployment,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingRestDeployment,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "creating_rest_methods",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateCreatingRestDeployment,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_creating_rest_deployment(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.creating_rest_deployment(ctx).await? {
            HandlerAction::Continue {
                state: CreatingRestDomain,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingRestDomain,
                suggested_delay,
            }),
            HandlerAction::Continue {
                state: AddingApiGatewayPermission,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateAddingApiGatewayPermission,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "creating_rest_deployment",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateCreatingRestDomain,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_creating_rest_domain(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.creating_rest_domain(ctx).await? {
            HandlerAction::Continue {
                state: CreatingRestBasePathMapping,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingRestBasePathMapping,
                suggested_delay,
            }),
            HandlerAction::Continue {
                state: CreatingRestDomain,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateCreatingRestDomain,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "creating_rest_domain",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateCreatingRestBasePathMapping,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_creating_rest_base_path_mapping(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.creating_rest_base_path_mapping(ctx).await? {
            HandlerAction::Continue {
                state: AddingApiGatewayPermission,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateAddingApiGatewayPermission,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "creating_rest_base_path_mapping",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateAddingApiGatewayPermission,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_adding_api_gateway_permission(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.adding_api_gateway_permission(ctx).await? {
            HandlerAction::Continue {
                state: WaitingForDns,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateWaitingForDns,
                suggested_delay,
            }),
            HandlerAction::Continue {
                state: RunningReadinessProbe,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateRunningReadinessProbe,
                suggested_delay,
            }),
            HandlerAction::Continue {
                state: ApplyingResourcePermissions,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateApplyingResourcePermissions,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "adding_api_gateway_permission",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateWaitingForDns,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_waiting_for_dns(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.waiting_for_dns(ctx).await? {
            HandlerAction::Continue {
                state: RunningReadinessProbe,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateRunningReadinessProbe,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "waiting_for_dns",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateRunningReadinessProbe,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_running_readiness_probe(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        // Only run readiness probe if configured and we have a URL (for public workers)
        if worker_config.readiness_probe.is_some() && !worker_config.public_endpoints.is_empty() {
            if let Some(url) = &self.url {
                let dns_override = readiness_probe_dns_override(
                    url,
                    self.fqdn.as_deref(),
                    self.load_balancer.as_ref(),
                );

                match run_readiness_probe_with_dns_override(ctx, url, dns_override).await {
                    Ok(()) => {
                        // Probe succeeded, proceed to Ready
                    }
                    Err(_) => {
                        // Probe failed, let the framework handle retries
                        return Ok(HandlerAction::Stay {
                            max_times: Some(READINESS_PROBE_MAX_ATTEMPTS),
                            suggested_delay: Some(Duration::from_secs(5)),
                        });
                    }
                }
            }
        }

        // Either no readiness probe needed, or probe succeeded.
        Ok(HandlerAction::Continue {
            state: UpdateApplyingResourcePermissions,
            suggested_delay: None,
        })
    }

    #[handler(
        state = UpdateApplyingResourcePermissions,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_applying_resource_permissions(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.applying_resource_permissions(ctx).await? {
            HandlerAction::Continue {
                state: UpdatingEnvVarsWithSelfBinding,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateEnvVarsWithSelfBinding,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "applying_resource_permissions",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateEnvVarsWithSelfBinding,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_env_vars_with_self_binding(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        match self.updating_env_vars_with_self_binding(ctx).await? {
            HandlerAction::Continue {
                state: CreatingEventSourceMappings,
                suggested_delay,
            } => Ok(HandlerAction::Continue {
                state: UpdateEventSourceMappings,
                suggested_delay,
            }),
            HandlerAction::Continue { state, .. } => Err(Self::unexpected_update_wrapper_state(
                &worker_config.id,
                "updating_env_vars_with_self_binding",
                state,
            )),
            HandlerAction::Stay {
                max_times,
                suggested_delay,
            } => Ok(HandlerAction::Stay {
                max_times,
                suggested_delay,
            }),
        }
    }

    #[handler(
        state = UpdateEventSourceMappings,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_event_source_mappings(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let current_config = ctx.desired_resource_config::<Worker>()?;
        let previous_config = ctx.previous_resource_config::<Worker>()?;

        // A higher limit must be in place before the mappings ask for it. The write is
        // idempotent, so a retry (including one resumed from a deployment that failed here before
        // the order was fixed) repeats it harmlessly.
        if concurrency_precedes_mappings(
            previous_config.concurrency_limit,
            current_config.concurrency_limit,
        ) {
            self.apply_reserved_concurrency(ctx, &current_config, &previous_config)
                .await?;
        }

        // Validation: Only allow at most one queue trigger per worker (non-retriable error)
        let queue_trigger_count = current_config
            .triggers
            .iter()
            .filter(|trigger| matches!(trigger, alien_core::WorkerTrigger::Queue { .. }))
            .count();

        if queue_trigger_count > 1 {
            return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                message: format!(
                    "Worker '{}' has {} queue triggers, but only one queue trigger per worker is currently supported",
                    current_config.id, queue_trigger_count
                ),
                resource_id: Some(current_config.id.clone()),
            }));
        }

        let aws_cfg = ctx.get_aws_config()?;
        if current_config.triggers != previous_config.triggers
            || current_config.has_queue_batches()
            || previous_config.has_queue_batches()
        {
            // Reconcile retained queues in place, including capacity-only updates.
            // Keep all owned IDs until each deletion succeeds so retries retain cleanup ownership.
            let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
            let mut desired_mappings = std::collections::HashSet::new();
            for trigger in &current_config.triggers {
                if let alien_core::WorkerTrigger::Queue { queue, .. } = trigger {
                    desired_mappings.insert(
                        self.create_queue_event_source_mapping(
                            ctx,
                            aws_cfg,
                            &current_config,
                            queue,
                        )
                        .await?,
                    );
                }
            }
            for uuid in self.event_source_mappings.clone() {
                if desired_mappings.contains(&uuid) {
                    continue;
                }
                match client.delete_event_source_mapping(&uuid).await {
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.error,
                            Some(alien_client_core::ErrorData::RemoteResourceNotFound { .. })
                        ) => {}
                    Err(error) => {
                        return Err(error.context(ErrorData::CloudPlatformError {
                            message: format!(
                                "Failed to remove queue event source mapping '{uuid}'"
                            ),
                            resource_id: Some(current_config.id.clone()),
                        }))
                    }
                }
                self.event_source_mappings.retain(|owned| owned != &uuid);
            }
        }

        let triggers_changed = current_config.triggers != previous_config.triggers;
        if triggers_changed {
            // Retained buckets are updated in place below. Only detach removed sources.
            for trigger in &previous_config.triggers {
                if let alien_core::WorkerTrigger::Storage { storage, .. } = trigger {
                    let retained = current_config.triggers.iter().any(|trigger| {
                        matches!(trigger, alien_core::WorkerTrigger::Storage { storage: current, .. } if current == storage)
                    });
                    if !retained {
                        self.remove_storage_notification(ctx, storage).await?;
                    }
                }
            }

            // Clean up old EventBridge schedule triggers
            if !self.eventbridge_rule_names.is_empty() {
                let eventbridge_client = ctx
                    .service_provider
                    .get_aws_eventbridge_client(aws_cfg)
                    .await?;

                for rule_name in self.eventbridge_rule_names.clone() {
                    delete_schedule_rule(
                        eventbridge_client.as_ref(),
                        &current_config.id,
                        &rule_name,
                    )
                    .await
                    .context(ErrorData::CloudPlatformError {
                        message: format!("Failed to delete old EventBridge rule '{rule_name}'"),
                        resource_id: Some(current_config.id.clone()),
                    })?;
                    self.eventbridge_rule_names
                        .retain(|name| name != &rule_name);
                }
                self.eventbridge_permission_statement_ids.clear();
            }

            // Recreate storage triggers
            let worker_name = self.worker_name.as_deref().unwrap_or("unknown");
            let function_arn = self.arn.as_deref().unwrap_or("unknown");

            for trigger in &current_config.triggers {
                if let alien_core::WorkerTrigger::Storage {
                    storage: storage_ref,
                    events,
                } = trigger
                {
                    let storage_controller = ctx
                        .require_dependency::<crate::storage::AwsStorageController>(storage_ref)?;
                    let bucket_name =
                        storage_controller.bucket_name.as_deref().ok_or_else(|| {
                            AlienError::new(ErrorData::DependencyNotReady {
                                resource_id: current_config.id.clone(),
                                dependency_id: storage_ref.id.clone(),
                            })
                        })?;

                    let statement_id = format!("{}-s3-{}", worker_name, storage_ref.id);

                    let permission_request = AddPermissionRequest::builder()
                        .statement_id(statement_id.clone())
                        .action("lambda:InvokeFunction".to_string())
                        .principal("s3.amazonaws.com".to_string())
                        .source_arn(format!("arn:aws:s3:::{}", bucket_name))
                        .source_account(ctx.get_aws_config()?.account_id.clone())
                        .build();
                    // On a protected install the verifier checks this grant against the signed stack
                    // and adds it.
                    if let Some(statements) =
                        verifier::protected_statements(ctx, &current_config.id)?
                    {
                        let write = verifier::CloudWrite::AddPermission {
                            function_name: worker_name.to_string(),
                            request: verifier::CloudWrite::body(&permission_request)?,
                        };
                        self.write_through_verifier(
                            ctx,
                            statements,
                            &current_config.id,
                            worker_name,
                            vec![write],
                        )
                        .await?;
                    } else {
                        let lambda_client =
                            ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;

                        match lambda_client
                            .add_permission(worker_name, permission_request)
                            .await
                        {
                            Ok(_) => {}
                            Err(e) if is_remote_resource_conflict(&e) => {
                                info!(
                                    worker=%current_config.id,
                                    statement_id=%statement_id,
                                    "S3 invoke permission already exists; treating as created"
                                );
                            }
                            Err(e) => {
                                return Err(e.context(ErrorData::CloudPlatformError {
                                    message: format!(
                                        "Failed to add S3 invoke permission for storage '{}'",
                                        storage_ref.id
                                    ),
                                    resource_id: Some(current_config.id.clone()),
                                }));
                            }
                        }
                    }

                    let s3_client = ctx.service_provider.get_aws_s3_client(aws_cfg).await?;
                    let mut notification_config = s3_client
                        .get_bucket_notification_configuration(bucket_name)
                        .await
                        .context(ErrorData::CloudPlatformError {
                            message: format!(
                                "Failed to get notification configuration for bucket '{}'",
                                bucket_name
                            ),
                            resource_id: Some(current_config.id.clone()),
                        })?;

                    let s3_events = alien_core::storage_notifications::aws_trigger_events(events);

                    replace_lambda_notification_config(
                        &mut notification_config,
                        LambdaFunctionConfiguration {
                            id: Some(statement_id.clone()),
                            lambda_function_arn: function_arn.to_string(),
                            events: s3_events,
                            filter: None,
                        },
                    );

                    self.put_storage_trigger_notification(
                        ctx,
                        &current_config.id,
                        &storage_ref.id,
                        bucket_name,
                        &notification_config,
                        false,
                    )
                    .await?;

                    if !self.s3_permission_statement_ids.contains(&statement_id) {
                        self.s3_permission_statement_ids.push(statement_id);
                    }
                }
            }

            // Recreate schedule triggers
            for (index, trigger) in current_config.triggers.iter().enumerate() {
                if let alien_core::WorkerTrigger::Schedule { cron } = trigger {
                    let rule_name = format!("{}-cron-{}", worker_name, index);
                    let schedule_expression =
                        crate::worker::crontab_to_eventbridge::crontab_to_eventbridge(cron)
                            .map_err(|e| {
                                AlienError::new(ErrorData::ResourceConfigInvalid {
                                    message: format!("Invalid cron expression '{}': {}", cron, e),
                                    resource_id: Some(current_config.id.clone()),
                                })
                            })?;

                    let eventbridge_client = ctx
                        .service_provider
                        .get_aws_eventbridge_client(aws_cfg)
                        .await?;

                    let rule_response = eventbridge_client
                        .put_rule(PutRuleRequest {
                            name: rule_name.clone(),
                            schedule_expression,
                            state: Some("ENABLED".to_string()),
                            description: Some(format!(
                                "Schedule trigger for worker '{}'",
                                current_config.id
                            )),
                            tags: Some(eventbridge_tags(ctx.resource_prefix, &current_config.id)),
                        })
                        .await
                        .context(ErrorData::CloudPlatformError {
                            message: format!("Failed to create EventBridge rule '{}'", rule_name),
                            resource_id: Some(current_config.id.clone()),
                        })?;

                    // Recorded before its target exists, so a delete after a failed
                    // PutTargets still removes the rule.
                    if !self.eventbridge_rule_names.contains(&rule_name) {
                        self.eventbridge_rule_names.push(rule_name.clone());
                    }
                    let rule_arn = rule_response.rule_arn.unwrap_or_default();
                    let statement_id = format!("{}-eb-{}", worker_name, index);
                    let permission_request = AddPermissionRequest::builder()
                        .statement_id(statement_id.clone())
                        .action("lambda:InvokeFunction".to_string())
                        .principal("events.amazonaws.com".to_string())
                        .source_arn(rule_arn)
                        .build();
                    // On a protected install the verifier checks this grant against the signed stack
                    // and adds it.
                    if let Some(statements) =
                        verifier::protected_statements(ctx, &current_config.id)?
                    {
                        let write = verifier::CloudWrite::AddPermission {
                            function_name: worker_name.to_string(),
                            request: verifier::CloudWrite::body(&permission_request)?,
                        };
                        self.write_through_verifier(
                            ctx,
                            statements,
                            &current_config.id,
                            worker_name,
                            vec![write],
                        )
                        .await?;
                    } else {
                        let lambda_client =
                            ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;

                        match lambda_client
                            .add_permission(worker_name, permission_request)
                            .await
                        {
                            Ok(_) => {}
                            Err(e) if is_remote_resource_conflict(&e) => {
                                info!(
                                    worker=%current_config.id,
                                    statement_id=%statement_id,
                                    "EventBridge invoke permission already exists; treating as created"
                                );
                            }
                            Err(e) => {
                                return Err(e.context(ErrorData::CloudPlatformError {
                                    message: format!(
                                        "Failed to add EventBridge invoke permission for rule '{}'",
                                        rule_name
                                    ),
                                    resource_id: Some(current_config.id.clone()),
                                }));
                            }
                        }
                    }

                    self.put_schedule_target(ctx, &current_config.id, &rule_name, function_arn)
                        .await?;

                    if !self
                        .eventbridge_permission_statement_ids
                        .contains(&statement_id)
                    {
                        self.eventbridge_permission_statement_ids.push(statement_id);
                    }
                }
            }
        } else {
            info!(worker=%current_config.id, "No trigger changes detected");
        }

        Ok(HandlerAction::Continue {
            state: UpdatingConcurrency,
            suggested_delay: None,
        })
    }

    #[handler(
        state = UpdatingConcurrency,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn updating_concurrency(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let config = ctx.desired_resource_config::<Worker>()?;
        // Always checked against the live function: a raise or removal normally went out before
        // the mappings, but a deployment saved here by an older release did not get it.
        let prev_config = ctx.previous_resource_config::<Worker>()?;
        self.apply_reserved_concurrency(ctx, &config, &prev_config)
            .await?;

        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: None,
        })
    }

    // ─────────────── DELETE FLOW ──────────────────────────────
    #[flow_entry(Delete)]
    #[handler(
        state = DeleteStart,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn delete_start(
        &mut self,
        _ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        self.url = None;
        Ok(HandlerAction::Continue {
            state: DeletingApiGateway,
            suggested_delay: None,
        })
    }

    #[handler(
        state = DeletingApiGateway,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn deleting_api_gateway(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        // A domain name recorded but never confirmed may not exist, or may not be ours. This role
        // may delete only domains that carry our tags, so AWS would answer a delete of a missing
        // one with AccessDenied: check it with a read before deleting anything under its name.
        if self.domain_name.is_some() && !self.domain_confirmed {
            self.confirm_recorded_domain(ctx, &worker_config).await?;
        }

        // Ordering matters: delete API mapping before domain name, domain name before API.
        // A worker is V1 xor V2, so at most one branch of each pair runs. The REST V1
        // order is the same — base path mapping, then domain, then the REST API, whose
        // deletion cascades to resources, methods, deployments, and stages.
        if let (Some(domain_name), true) = (self.domain_name.clone(), self.rest_api_id.is_some()) {
            // An imported worker never learns its mapping key, so fall back to the
            // literal the API reports for an empty base path. Deleting the domain
            // while a mapping still points at it fails.
            let base_path = self
                .rest_base_path
                .clone()
                .unwrap_or_else(|| "(none)".to_string());
            let client = ctx
                .service_provider
                .get_aws_apigateway_client(aws_cfg)
                .await?;
            // The mapping is authorized by its domain's tags, so the domain is the read.
            let outcome = delete_tag_scoped(
                client
                    .delete_base_path_mapping(&domain_name, &base_path)
                    .await,
                || async { client.get_domain_name(&domain_name).await.map(|_| ()) },
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to delete REST base path mapping".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;
            self.delete_removed_something = true;
            info!(worker=%worker_config.id, outcome=?outcome, "REST base path mapping removed");
        }
        self.rest_base_path = None;

        if let (Some(domain_name), Some(api_mapping_id)) =
            (self.domain_name.clone(), self.api_mapping_id.clone())
        {
            let client = ctx
                .service_provider
                .get_aws_apigatewayv2_client(aws_cfg)
                .await?;
            let outcome = delete_tag_scoped(
                client
                    .delete_api_mapping(&domain_name, &api_mapping_id)
                    .await,
                || async { client.get_domain_name(&domain_name).await.map(|_| ()) },
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to delete API mapping".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;
            self.delete_removed_something = true;
            info!(worker=%worker_config.id, outcome=?outcome, "API mapping removed");
        }
        self.api_mapping_id = None;

        if let Some(domain_name) = self.domain_name.clone() {
            let outcome = if self.rest_api_id.is_some() {
                let client = ctx
                    .service_provider
                    .get_aws_apigateway_client(aws_cfg)
                    .await?;
                delete_tag_scoped(client.delete_domain_name(&domain_name).await, || async {
                    client.get_domain_name(&domain_name).await.map(|_| ())
                })
                .await
            } else {
                let client = ctx
                    .service_provider
                    .get_aws_apigatewayv2_client(aws_cfg)
                    .await?;
                delete_tag_scoped(client.delete_domain_name(&domain_name).await, || async {
                    client.get_domain_name(&domain_name).await.map(|_| ())
                })
                .await
            }
            .context(ErrorData::CloudPlatformError {
                message: "Failed to delete custom domain".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;
            self.delete_removed_something = true;
            info!(worker=%worker_config.id, domain=%domain_name, outcome=?outcome, "Custom domain removed");
        }
        self.domain_name = None;
        self.domain_confirmed = false;

        // Deleting the API cascades to routes, integrations, and stages.
        if let Some(api_id) = self.api_id.clone() {
            let client = ctx
                .service_provider
                .get_aws_apigatewayv2_client(aws_cfg)
                .await?;
            let outcome = delete_tag_scoped(client.delete_api(&api_id).await, || async {
                client.get_api(&api_id).await.map(|_| ())
            })
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to delete API Gateway".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;
            self.delete_removed_something = true;
            info!(worker=%worker_config.id, api_id=%api_id, outcome=?outcome, "API Gateway removed");
        }
        self.api_id = None;
        self.integration_id = None;
        self.route_id = None;

        if let Some(rest_api_id) = self.rest_api_id.clone() {
            let client = ctx
                .service_provider
                .get_aws_apigateway_client(aws_cfg)
                .await?;
            let outcome = delete_tag_scoped(client.delete_rest_api(&rest_api_id).await, || async {
                client.get_rest_api(&rest_api_id).await.map(|_| ())
            })
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to delete REST API".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;
            self.delete_removed_something = true;
            info!(worker=%worker_config.id, rest_api_id=%rest_api_id, outcome=?outcome, "REST API removed");
        }
        self.rest_api_id = None;
        self.rest_root_resource_id = None;
        self.rest_proxy_resource_id = None;
        self.rest_deployment_id = None;
        self.stage_name = None;

        Ok(HandlerAction::Continue {
            state: DeletingEventSourceMappings,
            suggested_delay: None,
        })
    }

    #[handler(
        state = DeletingEventSourceMappings,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn deleting_event_source_mappings(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        // Linear flow principle: Always perform this state, even if no event source mappings
        if !self.event_source_mappings.is_empty() {
            info!(worker=%worker_config.id, mappings=?self.event_source_mappings, "Deleting event source mappings");

            // Each mapping leaves the list once it is gone, so a retry resumes after it.
            while let Some(uuid) = self.event_source_mappings.first().cloned() {
                let outcome =
                    delete_tag_scoped(client.delete_event_source_mapping(&uuid).await, || async {
                        client.get_event_source_mapping(&uuid).await.map(|_| ())
                    })
                    .await
                    .context(ErrorData::CloudPlatformError {
                        message: format!("Failed to delete event source mapping '{}'", uuid),
                        resource_id: Some(worker_config.id.clone()),
                    })?;
                info!(worker=%worker_config.id, uuid=%uuid, outcome=?outcome, "Event source mapping removed");
                self.event_source_mappings.remove(0);
            }
        } else {
            info!(worker=%worker_config.id, "No event source mappings to delete");
        }

        // Derive ownership even if a successful PUT was never checkpointed. During an
        // interrupted update the previous config may still own a removed source.
        let mut storages = Vec::new();
        let previous = ctx
            .state
            .resources
            .get(&worker_config.id)
            .and_then(|state| state.previous_config.as_ref())
            .and_then(|config| config.downcast_ref::<Worker>());
        for config in std::iter::once(worker_config).chain(previous) {
            for trigger in &config.triggers {
                if let alien_core::WorkerTrigger::Storage { storage, .. } = trigger {
                    if !storages.contains(storage) {
                        storages.push(storage.clone());
                    }
                }
            }
        }
        for storage in storages {
            self.remove_storage_notification(ctx, &storage).await?;
        }

        // Always continue to DeletingScheduleTriggers state (linear flow)
        Ok(HandlerAction::Continue {
            state: DeletingScheduleTriggers,
            suggested_delay: None,
        })
    }

    #[handler(
        state = DeletingScheduleTriggers,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn deleting_schedule_triggers(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let aws_cfg = ctx.get_aws_config()?;

        // Delete EventBridge rules and their targets
        if !self.eventbridge_rule_names.is_empty() {
            info!(
                worker=%worker_config.id,
                rules=?self.eventbridge_rule_names,
                "Deleting EventBridge schedule triggers"
            );

            let eventbridge_client = ctx
                .service_provider
                .get_aws_eventbridge_client(aws_cfg)
                .await?;

            for rule_name in self.eventbridge_rule_names.clone() {
                delete_schedule_rule(eventbridge_client.as_ref(), &worker_config.id, &rule_name)
                    .await
                    .context(ErrorData::CloudPlatformError {
                        message: format!("Failed to delete EventBridge rule '{rule_name}'"),
                        resource_id: Some(worker_config.id.clone()),
                    })?;
                self.eventbridge_rule_names
                    .retain(|name| name != &rule_name);
            }
        }

        // Clear EventBridge permission statement IDs
        // (Lambda permissions are removed when the worker is deleted)
        self.eventbridge_permission_statement_ids.clear();

        // A protected install's functions change only through its verifier, which deletes
        // them as they are. Lambda then releases the function's ENIs itself, which takes longer
        // than a detach before the delete; WaitingForVpcEnisReleased waits for that.
        if verifier::is_protected(ctx) {
            return Ok(HandlerAction::Continue {
                state: DeletingWorker,
                suggested_delay: None,
            });
        }
        // Detach the Lambda from the VPC before deleting it. AWS otherwise
        // keeps Lambda-managed ENIs around after function deletion, which can
        // block Terraform/CloudFormation from deleting customer-owned subnets.
        Ok(HandlerAction::Continue {
            state: DetachingVpcConfig,
            suggested_delay: None,
        })
    }

    #[handler(
        state = DetachingVpcConfig,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn detaching_vpc_config(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &worker_config.id);

        if self.get_vpc_config(ctx)?.is_none() {
            return Ok(HandlerAction::Continue {
                state: DeletingWorker,
                suggested_delay: None,
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let function_identifier = self.arn.as_deref().unwrap_or(&aws_worker_name);
        let request = UpdateFunctionConfigurationRequest::builder()
            .vpc_config(
                VpcConfig::builder()
                    .subnet_ids(Vec::new())
                    .security_group_ids(Vec::new())
                    .build(),
            )
            .build();

        // The update is granted, like the delete, only on functions carrying the stack's tags.
        let outcome = delete_tag_scoped(
            client
                .update_function_configuration(function_identifier, request)
                .await,
            || async {
                client
                    .get_function_concurrency(function_identifier)
                    .await
                    .map(|_| ())
            },
        )
        .await
        .context(ErrorData::CloudPlatformError {
            message: "Failed to detach Lambda worker from VPC".to_string(),
            resource_id: Some(worker_config.id.clone()),
        })?;
        match outcome {
            TagScopedDelete::Deleted => {
                info!(worker=%worker_config.id, "Lambda VPC config detach requested");
                self.wait_for_lambda_started_at = None;
                Ok(HandlerAction::Continue {
                    state: DetachVpcWaitForActive,
                    suggested_delay: Some(Duration::from_secs(5)),
                })
            }
            TagScopedDelete::Gone => {
                info!(worker=%worker_config.id, "Lambda already gone while detaching VPC config");
                Ok(HandlerAction::Continue {
                    state: DeletingWorker,
                    suggested_delay: None,
                })
            }
        }
    }

    #[handler(
        state = DetachVpcWaitForActive,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn detach_vpc_wait_for_active(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &worker_config.id);
        let function_identifier = self.arn.as_deref().unwrap_or(&aws_worker_name);
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;

        match client
            .get_function_configuration(function_identifier, None)
            .await
        {
            Ok(result) => {
                if let Some(stay) =
                    self.poll_lambda_wait(ctx, &result, &worker_config.id, "Lambda VPC detach")?
                {
                    return Ok(stay);
                }
                Ok(HandlerAction::Continue {
                    state: DeletingWorker,
                    suggested_delay: None,
                })
            }
            // A function that is gone has no tags, so the read is denied rather than not found.
            Err(e) if is_remote_not_found(&e) || is_remote_access_denied(&e) => {
                Ok(HandlerAction::Continue {
                    state: DeletingWorker,
                    suggested_delay: None,
                })
            }
            Err(e) => Err(e.context(ErrorData::CloudPlatformError {
                message: "Failed to check Lambda VPC detach status".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })),
        }
    }

    #[handler(
        state = DeletingWorker,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn deleting_function(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &worker_config.id);
        info!(name=%aws_worker_name, "Deleting worker itself: {}", aws_worker_name);

        if verifier::is_protected(ctx) {
            let verifier = verifier::LambdaVerifier::new(client, ctx.resource_prefix);
            let deleted =
                verifier::delete_workload(&verifier, &worker_config.id, &aws_worker_name).await?;
            info!(name=%aws_worker_name, existed=deleted.existed, "The verifier deleted the function, waiting until it is gone");
            return Ok(HandlerAction::Continue {
                state: DeleteWaitForNotFound,
                suggested_delay: None,
            });
        }

        let outcome = delete_tag_scoped(
            client.delete_function(&aws_worker_name, None).await,
            || async {
                client
                    .get_function_concurrency(&aws_worker_name)
                    .await
                    .map(|_| ())
            },
        )
        .await
        .context(ErrorData::CloudPlatformError {
            message: "Failed to delete Lambda worker".to_string(),
            resource_id: Some(worker_config.id.clone()),
        })?;
        info!(name=%aws_worker_name, outcome=?outcome, "Lambda function removed, waiting until it is gone");

        Ok(HandlerAction::Continue {
            state: DeleteWaitForNotFound,
            suggested_delay: None,
        })
    }

    #[handler(
        state = DeleteWaitForNotFound,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn delete_wait_for_not_found(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let arn = self.arn.as_ref();
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &worker_config.id);
        let lookup_identifier = arn.map(|a| a.as_str()).unwrap_or(&aws_worker_name);

        match client
            .get_function_configuration(lookup_identifier, None)
            .await
        {
            // The delete above succeeded or confirmed the function gone, so this read only
            // waits for it to disappear. GetFunctionConfiguration is granted only on functions
            // with the stack's tags and a deleted function has none, so AccessDenied means gone
            // here just as NotFound does.
            Err(e)
                if matches!(
                    e.error,
                    Some(
                        CloudClientErrorData::RemoteResourceNotFound { .. }
                            | CloudClientErrorData::RemoteAccessDenied { .. }
                    )
                ) =>
            {
                self.arn = None;
                self.url = None;
                self.worker_name = None;
                self.event_source_mappings.clear();
                if self.get_vpc_config(ctx)?.is_some() {
                    Ok(HandlerAction::Continue {
                        state: WaitingForVpcEnisReleased,
                        suggested_delay: Some(Duration::from_secs(10)),
                    })
                } else {
                    Ok(HandlerAction::Continue {
                        state: DeletingCertificate,
                        suggested_delay: None,
                    })
                }
            }
            Ok(_) => Ok(HandlerAction::Stay {
                max_times: Some(10),
                suggested_delay: Some(Duration::from_secs(10)),
            }),
            Err(e) => Err(e.context(ErrorData::CloudPlatformError {
                message: "Failed to check worker deletion status".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })),
        }
    }

    #[handler(
        state = WaitingForVpcEnisReleased,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn waiting_for_vpc_enis_released(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        if self.get_vpc_config(ctx)?.is_none() {
            return Ok(HandlerAction::Continue {
                state: DeletingCertificate,
                suggested_delay: None,
            });
        }
        let owns_network = Self::owns_network(ctx);
        let wait_started_at = *self.vpc_eni_wait_started_at.get_or_insert_with(Utc::now);

        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &worker_config.id);
        let network = ctx.require_dependency::<crate::network::AwsNetworkController>(
            &ResourceRef::new(Network::RESOURCE_TYPE, "default-network"),
        )?;
        let vpc_id = network.vpc_id.ok_or_else(|| {
            AlienError::new(ErrorData::DependencyNotReady {
                resource_id: worker_config.id.clone(),
                dependency_id: "default-network".to_string(),
            })
        })?;
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_ec2_client(aws_cfg).await?;

        let result = client
            .describe_network_interfaces(
                DescribeNetworkInterfacesRequest::builder()
                    .filters(vec![
                        Filter {
                            name: "description".to_string(),
                            values: vec![format!("AWS Lambda VPC ENI-{}*", aws_worker_name)],
                        },
                        Filter {
                            name: "interface-type".to_string(),
                            // Lambda changes detached ENIs to the ordinary interface type
                            // before its execution role can finish deleting them.
                            values: vec!["lambda".to_string(), "interface".to_string()],
                        },
                        Filter {
                            name: "vpc-id".to_string(),
                            values: vec![vpc_id],
                        },
                    ])
                    .build(),
            )
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to check Lambda VPC network interface cleanup".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;

        // Lambda can share an ENI named for another function; those interfaces are
        // inherently invisible to this function-name lookup. Do not filter by status:
        // detached/available interfaces still need the role for their final deletion.
        // Old leaked interfaces with the same name can therefore consume the full wait.
        let description_prefix = format!("AWS Lambda VPC ENI-{aws_worker_name}");
        let network_interfaces = result
            .network_interface_set
            .map(|set| set.items)
            .unwrap_or_default()
            .into_iter()
            .filter(|eni| {
                eni.description.as_deref().is_some_and(|description| {
                    lambda_eni_description_matches(description, &description_prefix)
                })
            })
            .collect::<Vec<_>>();

        if network_interfaces.is_empty() {
            self.vpc_eni_wait_started_at = None;
            return Ok(HandlerAction::Continue {
                state: DeletingCertificate,
                suggested_delay: None,
            });
        }

        let network_interface_ids = network_interfaces
            .iter()
            .filter_map(|eni| eni.network_interface_id.as_deref())
            .collect::<Vec<_>>();

        let waited_seconds = Utc::now()
            .signed_duration_since(wait_started_at)
            .num_seconds();
        if waited_seconds >= VPC_ENI_WAIT_SECONDS {
            self.vpc_eni_wait_started_at = None;
            // Continue so the certificate and log group are still removed. The network's own
            // owner deletes it later: for a runtime-owned network that is its controller, which
            // reports any interface that still blocks it; otherwise setup or the cloud owner.
            warn!(
                worker=%worker_config.id,
                network_interfaces=?network_interface_ids,
                wait_seconds=VPC_ENI_WAIT_SECONDS,
                owns_network,
                "Lambda VPC interfaces remain after the cleanup wait; continuing the worker deletion. The network owner deletes the network later; unshared interfaces may require manual cleanup after the execution role is removed"
            );
            return Ok(HandlerAction::Continue {
                state: DeletingCertificate,
                suggested_delay: None,
            });
        }

        info!(
            worker=%worker_config.id,
            network_interfaces=?network_interface_ids,
            waited_minutes=waited_seconds / 60,
            "Waiting for AWS to release the network interfaces of worker '{}', can take up to {} minutes",
            worker_config.id,
            VPC_ENI_WAIT_SECONDS / 60
        );

        Ok(HandlerAction::Stay {
            // The persisted wall-clock deadline bounds the wait; reconcile frequency must not
            // turn it into seconds, and a poll count must not cut it short.
            max_times: None,
            suggested_delay: Some(Duration::from_secs(10)),
        })
    }

    #[handler(
        state = DeletingCertificate,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn deleting_certificate(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        // Custom-domain certificates belong to the customer and may be shared.
        let mut certificate_arns: Vec<String> = self
            .certificate_arn
            .iter()
            .filter(|_| !self.uses_custom_domain)
            .cloned()
            .collect();
        if certificate_arns.is_empty() && self.certificate_import_token.is_none() {
            self.certificate_arn = None;
            return Ok(HandlerAction::Continue {
                state: DeletingLogGroup,
                suggested_delay: None,
            });
        }

        let aws_cfg = ctx.get_aws_config()?;
        let acm_client = ctx.service_provider.get_aws_acm_client(aws_cfg).await?;
        // An import whose response was lost left a certificate that only its token finds.
        if let Some(token) = self.certificate_import_token.as_deref() {
            let found = certificates_imported_with_token(acm_client.as_ref(), token)
                .await
                .context(ErrorData::CloudPlatformError {
                    message: "Failed to look up the certificates this worker imported".to_string(),
                    resource_id: Some(worker_config.id.clone()),
                })?;
            for certificate_arn in found.into_iter().flatten() {
                if !certificate_arns.contains(&certificate_arn) {
                    certificate_arns.push(certificate_arn);
                }
            }
        }
        for certificate_arn in &certificate_arns {
            let outcome = delete_imported_certificate(acm_client.as_ref(), certificate_arn)
                .await
                .context(ErrorData::CloudPlatformError {
                    message: format!("Failed to delete ACM certificate '{certificate_arn}'"),
                    resource_id: Some(worker_config.id.clone()),
                })?;
            info!(worker=%worker_config.id, certificate_arn=%certificate_arn, outcome=?outcome, "ACM certificate removed");
            // A retry after a later certificate fails must not delete this one again. Token
            // lookups list only certificates that still exist.
            if self.certificate_arn.as_ref() == Some(certificate_arn) {
                self.certificate_arn = None;
            }
        }
        self.certificate_arn = None;
        self.certificate_import_token = None;

        Ok(HandlerAction::Continue {
            state: DeletingLogGroup,
            suggested_delay: None,
        })
    }

    #[handler(
        state = DeletingLogGroup,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn deleting_log_group(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &worker_config.id);
        // The group `ensure_log_group` creates, or Lambda creates on first invoke, under the
        // function's own name.
        let log_group_name = format!("/aws/lambda/{aws_worker_name}");
        let aws_cfg = ctx.get_aws_config()?;
        let logs = ctx.service_provider.get_aws_logs_client(aws_cfg).await?;
        match logs.delete_log_group(&log_group_name).await {
            Ok(()) => info!(log_group = %log_group_name, "Deleted worker log group"),
            Err(error) if is_remote_not_found(&error) => {
                info!(log_group = %log_group_name, "Worker log group already deleted")
            }
            // A role installed before logs:DeleteLogGroup was granted. The function and
            // everything else are gone; returning the denial would only end the delete the
            // same way, so it is reported and the delete finishes.
            Err(error) if is_remote_access_denied(&error) => warn!(
                log_group = %log_group_name,
                "Not allowed to delete the worker log group; it is left behind. Re-run setup to grant logs:DeleteLogGroup."
            ),
            Err(error) => {
                return Err(error.context(ErrorData::CloudPlatformError {
                    message: format!("Failed to delete log group '{log_group_name}'"),
                    resource_id: Some(worker_config.id.clone()),
                }))
            }
        }

        Ok(HandlerAction::Continue {
            state: Deleted,
            suggested_delay: None,
        })
    }

    // ─────────────── TERMINALS ────────────────────────────────
    terminal_state!(
        state = CreateFailed,
        status = ResourceStatus::ProvisionFailed
    );

    terminal_state!(state = UpdateFailed, status = ResourceStatus::UpdateFailed);

    terminal_state!(state = DeleteFailed, status = ResourceStatus::DeleteFailed);

    terminal_state!(state = Deleted, status = ResourceStatus::Deleted);

    fn needs_update(&self, ctx: &ResourceControllerContext<'_>) -> Result<bool> {
        verifier::statements_changed(ctx, self.applied_config.as_deref())
    }

    #[handler(
        state = RefreshFailed,
        on_failure = RefreshFailed,
        status = ResourceStatus::RefreshFailed,
    )]
    async fn refresh_failed(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        self.ready(ctx).await
    }

    fn build_outputs(&self) -> Option<ResourceOutputs> {
        self.arn.as_ref().map(|arn| {
            // Map the load balancer endpoint for DNS management
            let load_balancer_endpoint = self
                .load_balancer
                .as_ref()
                .and_then(|lb| lb.endpoint.as_ref())
                .map(|endpoint| alien_core::LoadBalancerEndpoint {
                    dns_name: endpoint.dns_name.clone(),
                    hosted_zone_id: Some(endpoint.hosted_zone_id.clone()),
                });

            ResourceOutputs::new(WorkerOutputs {
                worker_name: self
                    .worker_name
                    .clone()
                    .unwrap_or_else(|| "worker-name-placeholder".to_string()),
                identifier: Some(arn.clone()),
                public_endpoints: self
                    .url
                    .as_ref()
                    .map(|url| {
                        std::collections::HashMap::from([(
                            "default".to_string(),
                            alien_core::PublicEndpointOutput {
                                host: alien_core::public_url_host(url).unwrap_or_default(),
                                protocol: alien_core::ExposeProtocol::Http,
                                port: alien_core::public_url_port(url).unwrap_or(443),
                                url: url.clone(),
                                wildcard_host: None,
                                load_balancer_endpoint,
                            },
                        )])
                    })
                    .unwrap_or_default(),
                commands_push_target: self.worker_name.clone(),
            })
        })
    }

    fn get_binding_params(&self) -> Result<Option<serde_json::Value>> {
        use alien_core::bindings::{BindingValue, LambdaWorkerBinding, WorkerBinding};

        if let (Some(worker_name), Some(arn)) = (&self.worker_name, &self.arn) {
            // Extract region from ARN: arn:aws:lambda:us-east-1:123456789:function:name
            let region = arn.split(':').nth(3).unwrap_or("us-east-1").to_string();

            let binding = WorkerBinding::Lambda(LambdaWorkerBinding {
                worker_name: BindingValue::Value(worker_name.clone()),
                region: BindingValue::Value(region),
                url: self.url.as_ref().map(|u| BindingValue::Value(u.clone())),
            });
            Ok(Some(
                serde_json::to_value(binding).into_alien_error().context(
                    ErrorData::ResourceStateSerializationFailed {
                        resource_id: "binding".to_string(),
                        message: "Failed to serialize binding parameters".to_string(),
                    },
                )?,
            ))
        } else {
            Ok(None)
        }
    }
}

// Separate impl block for helper methods
impl AwsWorkerController {
    /// Creates the function's log group with a retention period before the
    /// function exists. Otherwise Lambda creates `/aws/lambda/<name>` on the
    /// first invocation and keeps its logs forever. A group that already
    /// exists (an earlier attempt, or a worker recreated under the same name)
    /// gets the retention period too.
    ///
    /// Deleting the worker keeps the group, as the CloudFormation template's
    /// `Retain` policy does: its logs outlive the function for debugging and
    /// expire on their own.
    ///
    /// The management role's permissions are fixed at setup, and a setup that
    /// predates these log permissions lacks them. Access denied therefore does
    /// not fail the worker: it is recorded in `log_group_denial`, which
    /// the heartbeat reports as a warning, and Lambda creates the group on first
    /// invoke without a retention period. Once a setup update grants them, Ready
    /// sets the retention period.
    ///
    /// To verify against AWS: deploy an AWS worker with the push model, run
    /// `aws logs describe-log-groups --log-group-name-prefix /aws/lambda/<prefix>-<worker>`
    /// and check `retentionInDays` is 365 before the first invocation.
    async fn ensure_log_group(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
        aws_cfg: &alien_aws_clients::AwsClientConfig,
        function_name: &str,
        resource_id: &str,
    ) -> Result<()> {
        let logs = ctx.service_provider.get_aws_logs_client(aws_cfg).await?;
        let log_group_name = format!("/aws/lambda/{function_name}");

        match logs
            .create_log_group(
                CreateLogGroupRequest::builder()
                    .log_group_name(log_group_name.clone())
                    .build(),
            )
            .await
        {
            Ok(()) => info!(log_group = %log_group_name, "Created worker log group"),
            Err(error) if is_remote_resource_conflict(&error) => {
                info!(log_group = %log_group_name, "Worker log group already exists")
            }
            Err(error) if is_remote_access_denied(&error) => {
                let denial = format!(
                    "logs:CreateLogGroup was denied: {}",
                    remote_rejection_message(&error)
                );
                warn!(
                    log_group = %log_group_name,
                    %denial,
                    "Not allowed to create the worker log group; Lambda creates it on first invoke without a retention period. Run a setup update to grant logs:CreateLogGroup."
                );
                self.log_group_denial = Some(denial);
                return Ok(());
            }
            Err(error) => {
                return Err(error.context(ErrorData::CloudPlatformError {
                    message: format!("Failed to create log group '{log_group_name}'"),
                    resource_id: Some(resource_id.to_string()),
                }))
            }
        }

        match logs
            .put_retention_policy(
                PutRetentionPolicyRequest::builder()
                    .log_group_name(log_group_name.clone())
                    .retention_in_days(AWS_LOG_RETENTION_DAYS)
                    .build(),
            )
            .await
        {
            Ok(()) => {
                self.log_retention_days = Some(AWS_LOG_RETENTION_DAYS);
                self.log_group_denial = None;
                Ok(())
            }
            Err(error) if is_remote_access_denied(&error) => {
                let denial = format!(
                    "logs:PutRetentionPolicy was denied: {}",
                    remote_rejection_message(&error)
                );
                warn!(
                    log_group = %log_group_name,
                    %denial,
                    "Not allowed to set the worker log group's retention; its logs are not kept for the required period. Run a setup update to grant logs:PutRetentionPolicy."
                );
                self.log_group_denial = Some(denial);
                Ok(())
            }
            Err(error) => Err(error.context(ErrorData::CloudPlatformError {
                message: format!("Failed to set the retention of log group '{log_group_name}'"),
                resource_id: Some(resource_id.to_string()),
            })),
        }
    }

    /// Where a missing image waits, in the controller's own state, for ECR replication: the
    /// bound from the first missing check, after which the step fails with the clear error.
    /// A step that finds the image present clears the start. The delay grows with the time
    /// waited (5 s, then about doubling, up to 60 s) and comes from the delayed requeue, never
    /// from a sleep. Returns `None` when the image is present and the step may go on.
    fn wait_for_image(
        &mut self,
        presence: ImageInRegion,
        retry_state: AwsWorkerState,
        resource_id: &str,
    ) -> Result<Option<AwsWorkerHandlerAction>> {
        self.wait_for_image_at(presence, retry_state, resource_id, Utc::now())
    }

    fn wait_for_image_at(
        &mut self,
        presence: ImageInRegion,
        retry_state: AwsWorkerState,
        resource_id: &str,
        now: chrono::DateTime<Utc>,
    ) -> Result<Option<AwsWorkerHandlerAction>> {
        let missing = match presence {
            ImageInRegion::Present => {
                self.wait_for_image_started_at = None;
                return Ok(None);
            }
            ImageInRegion::Missing(missing) => missing,
        };
        let started_at = *self.wait_for_image_started_at.get_or_insert(now);
        let waited = now.signed_duration_since(started_at).num_seconds().max(0);
        if waited >= IMAGE_REPLICATION_WAIT_SECONDS {
            self.wait_for_image_started_at = None;
            return Err(missing.into_error(resource_id));
        }
        let delay = (waited as u64).clamp(5, 60);
        info!(
            resource_id,
            waited_seconds = waited,
            "Image has not reached the function's region yet; checking again in {delay}s"
        );
        Ok(Some(AwsWorkerHandlerAction::Continue {
            state: retry_state,
            suggested_delay: Some(Duration::from_secs(delay)),
        }))
    }

    /// Checks, before Lambda create/update, that the image is in the Lambda's region when it
    /// lives in another one. Never lets Lambda use an image that is not there.
    async fn ensure_image_replicated(
        ctx: &ResourceControllerContext<'_>,
        aws_cfg: &alien_core::AwsClientConfig,
        image_uri: &str,
        resource_id: &str,
    ) -> Result<ImageInRegion> {
        let Some(image) = super::ecr_region::parse_ecr_image_ref(image_uri) else {
            return Ok(ImageInRegion::Present);
        };
        if image.region == aws_cfg.region {
            return Ok(ImageInRegion::Present);
        }
        let mut source_cfg = aws_cfg.clone();
        source_cfg.region = image.region.clone();
        let source = ctx.service_provider.get_aws_ecr_client(&source_cfg).await?;
        let target = ctx.service_provider.get_aws_ecr_client(aws_cfg).await?;
        super::ecr_region::ensure_image_in_region(
            image_uri,
            &aws_cfg.region,
            source.as_ref(),
            target.as_ref(),
            resource_id,
        )
        .await
    }

    /// Rewrite an ECR image URI to use the given region if it points to a different one.
    ///
    /// Lambda requires container images in the same region as the worker.
    /// When the management account's ECR is in a different region and private
    /// image replication copies images to the target region, the image URI must
    /// reference the replicated copy.
    ///
    /// Only rewrites URIs matching the ECR format: `{account}.dkr.ecr.{region}.amazonaws.com/...`
    fn rewrite_ecr_region_if_needed(image_uri: &str, target_region: &str) -> String {
        // ECR URI format: {account_id}.dkr.ecr.{region}.amazonaws.com/{repo}:{tag}
        let Some(host_end) = image_uri.find('/') else {
            return image_uri.to_string();
        };
        let host = &image_uri[..host_end];
        let parts: Vec<&str> = host.split('.').collect();
        // parts: [account_id, "dkr", "ecr", region, "amazonaws", "com"]
        if parts.len() >= 6
            && parts[1] == "dkr"
            && parts[2] == "ecr"
            && parts[4] == "amazonaws"
            && parts[3] != target_region
        {
            let new_host = format!("{}.dkr.ecr.{}.amazonaws.com", parts[0], target_region);
            format!("{}{}", new_host, &image_uri[host_end..])
        } else {
            image_uri.to_string()
        }
    }

    /// Worker-only batch changes do not schedule a queue update. Check setup-owned
    /// queues before changing the worker, and increase Live visibility before enabling
    /// its mapping. Both writes are idempotent if a response or checkpoint is lost.
    async fn ensure_batch_queue_visibility(
        &self,
        ctx: &ResourceControllerContext<'_>,
        worker: &Worker,
        apply: bool,
    ) -> Result<()> {
        for trigger in &worker.triggers {
            let alien_core::WorkerTrigger::Queue {
                queue,
                batch: Some(batch),
            } = trigger
            else {
                continue;
            };
            let required = worker
                .timeout_seconds
                .saturating_mul(6)
                .saturating_add(batch.max_window_seconds)
                .clamp(30, 43_200);
            let controller =
                ctx.require_dependency::<crate::queue::aws::AwsQueueController>(queue)?;
            let url = controller.queue_url.as_deref().ok_or_else(|| {
                AlienError::new(ErrorData::DependencyNotReady {
                    resource_id: worker.id.clone(),
                    dependency_id: queue.id.clone(),
                })
            })?;
            let client = ctx
                .service_provider
                .get_aws_sqs_client(ctx.get_aws_config()?)
                .await?;
            let attributes = client
                .get_queue_attributes(
                    url,
                    alien_aws_clients::sqs::GetQueueAttributesRequest::builder()
                        .attribute_names(vec!["VisibilityTimeout".into()])
                        .build(),
                )
                .await
                .context(ErrorData::CloudPlatformError {
                    message: format!(
                        "Cannot verify visibility for queue '{}' before batching",
                        queue.id
                    ),
                    resource_id: Some(worker.id.clone()),
                })?;
            let current = attributes
                .get_queue_attributes_result
                .attributes
                .iter()
                .find(|attribute| attribute.name == "VisibilityTimeout")
                .and_then(|attribute| attribute.value.parse::<u32>().ok())
                .ok_or_else(|| {
                    AlienError::new(ErrorData::ResourceConfigInvalid {
                        message: format!(
                            "Queue '{}' returned no valid visibility timeout",
                            queue.id
                        ),
                        resource_id: Some(worker.id.clone()),
                    })
                })?;
            if current >= required {
                continue;
            }
            let resource = ctx.desired_stack.resources.get(&queue.id).ok_or_else(|| {
                AlienError::new(ErrorData::DependencyNotReady {
                    resource_id: worker.id.clone(),
                    dependency_id: queue.id.clone(),
                })
            })?;
            if resource.lifecycle != alien_core::ResourceLifecycle::Live {
                return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                    message: format!("Queue '{}' is setup-owned: rerun setup with VisibilityTimeout at least {required} seconds before enabling batching (current {current})", queue.id),
                    resource_id: Some(worker.id.clone()),
                }));
            }
            if apply {
                client
                    .set_queue_attributes(
                        url,
                        alien_aws_clients::sqs::SetQueueAttributesRequest::builder()
                            .attributes(std::collections::HashMap::from([(
                                "VisibilityTimeout".into(),
                                required.to_string(),
                            )]))
                            .build(),
                    )
                    .await
                    .context(ErrorData::CloudPlatformError {
                        message: format!(
                            "Cannot increase queue '{}' visibility before enabling batching",
                            queue.id
                        ),
                        resource_id: Some(worker.id.clone()),
                    })?;
            }
        }
        Ok(())
    }

    /// Creates an SQS event source mapping for a queue trigger
    async fn create_queue_event_source_mapping(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
        aws_cfg: &alien_aws_clients::AwsClientConfig,
        worker_config: &alien_core::Worker,
        queue_ref: &alien_core::ResourceRef,
    ) -> Result<String> {
        self.ensure_batch_queue_visibility(ctx, worker_config, true)
            .await?;
        let batch = worker_config.queue_batch_config(&queue_ref.id);
        if let Some(batch) = batch {
            batch.validate().context(ErrorData::ResourceConfigInvalid {
                message: "Invalid queue batch settings".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })?;
        }
        let batch_size = batch.map_or(1, |batch| batch.max_messages as i32);
        let window = batch.map_or(0, |batch| batch.max_window_seconds as i32);
        let response_types = if batch.is_some() {
            vec!["ReportBatchItemFailures".to_string()]
        } else {
            Vec::new()
        };
        let scaling = alien_aws_clients::lambda::ScalingConfig {
            maximum_concurrency: worker_config
                .queue_source_maximum_concurrency()
                .map(|capacity| capacity as i32),
        };
        let lambda_client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;

        // Get queue controller to access outputs
        let queue_controller =
            ctx.require_dependency::<crate::queue::aws::AwsQueueController>(queue_ref)?;
        let queue_outputs_wrapper = queue_controller.get_outputs().ok_or_else(|| {
            AlienError::new(ErrorData::DependencyNotReady {
                resource_id: worker_config.id.clone(),
                dependency_id: queue_ref.id.clone(),
            })
        })?;
        let queue_outputs = queue_outputs_wrapper
            .downcast_ref::<alien_core::QueueOutputs>()
            .ok_or_else(|| {
                AlienError::new(ErrorData::ResourceConfigInvalid {
                    message: "Invalid queue outputs type".to_string(),
                    resource_id: Some(worker_config.id.clone()),
                })
            })?;

        // Extract queue name from the queue URL
        let queue_name = if let Some(url) = &queue_outputs.identifier {
            // SQS URL format: https://sqs.region.amazonaws.com/account-id/queue-name
            url.split('/')
                .last()
                .unwrap_or(&queue_outputs.queue_name)
                .to_string()
        } else {
            queue_outputs.queue_name.clone()
        };

        // Construct SQS queue ARN: arn:aws:sqs:region:account-id:queue-name
        let queue_arn = format!(
            "arn:aws:sqs:{}:{}:{}",
            aws_cfg.region, aws_cfg.account_id, queue_name
        );

        info!(
            worker=%worker_config.id,
            queue_arn=%queue_arn,
            "Creating SQS event source mapping"
        );

        let worker_name = self.arn.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Worker ARN not available for event source mapping".to_string(),
                resource_id: Some(worker_config.id.clone()),
            })
        })?;

        let existing_mappings = lambda_client
            .list_event_source_mappings(ListEventSourceMappingsRequest {
                event_source_arn: Some(queue_arn.clone()),
                function_name: Some(worker_name.clone()),
                marker: None,
                max_items: None,
            })
            .await
            .context(ErrorData::CloudPlatformError {
                message: format!(
                    "Failed to list event source mappings for queue '{}'",
                    queue_name
                ),
                resource_id: Some(worker_config.id.clone()),
            })?;

        if let Some(existing_mapping) = existing_mappings
            .event_source_mappings
            .unwrap_or_default()
            .into_iter()
            .find(|mapping| {
                mapping.event_source_arn.as_deref() == Some(queue_arn.as_str())
                    && mapping.function_arn.as_deref() == Some(worker_name.as_str())
            })
        {
            if let Some(uuid) = existing_mapping.uuid {
                if !self.event_source_mappings.contains(&uuid) {
                    self.event_source_mappings.push(uuid.clone());
                }
                let was_batched = ctx
                    .state
                    .resources
                    .get(&worker_config.id)
                    .and_then(|state| state.previous_config.as_ref())
                    .and_then(|config| config.downcast_ref::<Worker>())
                    .is_some_and(|previous| previous.queue_batch_config(&queue_ref.id).is_some());
                if batch.is_none() && !was_batched {
                    return Ok(uuid);
                }
                let update = alien_aws_clients::lambda::UpdateEventSourceMappingRequest::builder()
                    .batch_size(batch_size)
                    .maximum_batching_window_in_seconds(window)
                    .function_response_types(response_types)
                    .scaling_config(scaling)
                    .build();
                if let Some(release) =
                    crate::core::verifier::protected_statements(ctx, &worker_config.id)?
                {
                    let verifier = crate::core::verifier::LambdaVerifier::new(
                        lambda_client.clone(),
                        ctx.resource_prefix,
                    );
                    crate::core::verifier::apply_resource_write(
                        &verifier,
                        release,
                        ctx.deployment_config.signed_config.as_ref(),
                        &worker_config.id,
                        vec![
                            crate::core::verifier::ResourceWrite::UpdateEventSourceMapping {
                                uuid: uuid.clone(),
                                request: serde_json::to_value(&update).into_alien_error().context(
                                    ErrorData::CloudPlatformError {
                                        message:
                                            "The event source mapping request does not serialize"
                                                .to_string(),
                                        resource_id: Some(worker_config.id.clone()),
                                    },
                                )?,
                            },
                        ],
                    )
                    .await?;
                } else {
                    lambda_client
                        .update_event_source_mapping(&uuid, update)
                        .await
                        .context(ErrorData::CloudPlatformError {
                            message: "Failed to reconcile queue event source mapping".to_string(),
                            resource_id: Some(worker_config.id.clone()),
                        })?;
                }
                info!(
                    worker=%worker_config.id,
                    queue_arn=%queue_arn,
                    uuid=%uuid,
                    "SQS event source mapping already exists; treating as created"
                );
                return Ok(uuid);
            }
        }

        let request = alien_aws_clients::lambda::CreateEventSourceMappingRequest::builder()
            .event_source_arn(queue_arn.clone())
            .function_name(worker_name.clone())
            .batch_size(batch_size)
            .maybe_maximum_batching_window_in_seconds(batch.map(|_| window))
            .maybe_function_response_types(batch.map(|_| response_types))
            .maybe_scaling_config(batch.map(|_| scaling))
            .enabled(true)
            .build();

        // On a protected install which queue feeds the function is the verifier's to set: it
        // checks the mapping against the signed stack and sends this very request.
        if let Some(release) = crate::core::verifier::protected_statements(ctx, &worker_config.id)?
        {
            let verifier = crate::core::verifier::LambdaVerifier::new(
                lambda_client.clone(),
                ctx.resource_prefix,
            );
            let written = crate::core::verifier::apply_resource_write(
                &verifier,
                release,
                ctx.deployment_config.signed_config.as_ref(),
                &worker_config.id,
                vec![
                    crate::core::verifier::ResourceWrite::CreateEventSourceMapping {
                        request: serde_json::to_value(&request).into_alien_error().context(
                            ErrorData::CloudPlatformError {
                                message: "The event source mapping request does not serialize"
                                    .to_string(),
                                resource_id: Some(worker_config.id.clone()),
                            },
                        )?,
                    },
                ],
            )
            .await?;
            let uuid = written.answers[0]["uuid"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| {
                    AlienError::new(ErrorData::CloudPlatformError {
                        message: "Queue event source mapping response has no UUID".to_string(),
                        resource_id: Some(worker_config.id.clone()),
                    })
                })?;
            if !self.event_source_mappings.contains(&uuid) {
                self.event_source_mappings.push(uuid.clone());
            }
            return Ok(uuid);
        }

        let response = match lambda_client.create_event_source_mapping(request).await {
            Ok(response) => response,
            Err(e) if is_remote_resource_conflict(&e) => {
                let existing_mappings = lambda_client
                    .list_event_source_mappings(ListEventSourceMappingsRequest {
                        event_source_arn: Some(queue_arn.clone()),
                        function_name: Some(worker_name.clone()),
                        marker: None,
                        max_items: None,
                    })
                    .await
                    .context(ErrorData::CloudPlatformError {
                        message: format!(
                            "Failed to list event source mappings for queue '{}' after conflict",
                            queue_name
                        ),
                        resource_id: Some(worker_config.id.clone()),
                    })?;

                existing_mappings
                    .event_source_mappings
                    .unwrap_or_default()
                    .into_iter()
                    .find(|mapping| {
                        mapping.event_source_arn.as_deref() == Some(queue_arn.as_str())
                            && mapping.function_arn.as_deref() == Some(worker_name.as_str())
                    })
                    .ok_or_else(|| {
                        AlienError::new(ErrorData::CloudPlatformError {
                            message: format!(
                                "Event source mapping for queue '{}' already exists but could not be found",
                                queue_name
                            ),
                            resource_id: Some(worker_config.id.clone()),
                        })
                    })?
            }
            Err(e) => {
                return Err(e.context(ErrorData::CloudPlatformError {
                    message: format!(
                        "Failed to create event source mapping for queue '{}'",
                        queue_name
                    ),
                    resource_id: Some(worker_config.id.clone()),
                }));
            }
        };

        if let Some(uuid) = response.uuid {
            if !self.event_source_mappings.contains(&uuid) {
                self.event_source_mappings.push(uuid.clone());
            }
            info!(
                worker=%worker_config.id,
                queue_arn=%queue_arn,
                uuid=%uuid,
                "Successfully created SQS event source mapping"
            );
            return Ok(uuid);
        }

        Err(AlienError::new(ErrorData::CloudPlatformError {
            message: "Queue event source mapping response has no UUID".to_string(),
            resource_id: Some(worker_config.id.clone()),
        }))
    }

    /// Brings the function's reserved concurrency to the desired limit when it changed.
    async fn apply_reserved_concurrency(
        &self,
        ctx: &ResourceControllerContext<'_>,
        config: &alien_core::Worker,
        prev_config: &alien_core::Worker,
    ) -> Result<()> {
        let aws_cfg = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_lambda_client(aws_cfg).await?;
        let aws_worker_name = get_aws_worker_name(ctx.resource_prefix, &config.id);

        // On a protected install the concurrency went to the verifier with the code and
        // configuration (UpdateConfigStart).
        if verifier::protected_statements(ctx, &config.id)?.is_some() {
            debug!(worker=%config.id, "Concurrency was part of the verifier's update");
        } else if config.concurrency_limit == prev_config.concurrency_limit {
            debug!(worker=%config.id, "Concurrency limit unchanged, skipping");
        } else {
            // Compare with the live function, not with the previous config: a deployment saved
            // here by an older release, or one that failed part-way, may not have had the write.
            let live = client
                .get_function_concurrency(&aws_worker_name)
                .await
                .context(ErrorData::CloudPlatformError {
                    message: "Failed to read worker reserved concurrency".to_string(),
                    resource_id: Some(config.id.clone()),
                })?
                .reserved_concurrent_executions;
            match (config.concurrency_limit, live) {
                (Some(limit), live) if live != Some(limit) => {
                    info!(worker=%config.id, limit=%limit, "Updating reserved concurrency on worker");
                    client
                        .put_function_concurrency(&aws_worker_name, limit)
                        .await
                        .map_err(|error| lambda_concurrency_error(error, &aws_cfg.region))
                        .context(ErrorData::CloudPlatformError {
                            message: "Failed to update worker reserved concurrency".to_string(),
                            resource_id: Some(config.id.clone()),
                        })?;
                }
                (None, Some(_)) => {
                    info!(worker=%config.id, "Removing reserved concurrency from worker");
                    client
                        .delete_function_concurrency(&aws_worker_name)
                        .await
                        .context(ErrorData::CloudPlatformError {
                            message: "Failed to remove worker reserved concurrency".to_string(),
                            resource_id: Some(config.id.clone()),
                        })?;
                }
                _ => debug!(worker=%config.id, "Reserved concurrency already matches, skipping"),
            }
        }
        Ok(())
    }

    // ─────────────── HELPER METHODS ────────────────────────────

    /// One poll of a bounded wait for a Lambda create or update. Returns `None` once the
    /// function is ready and a `Stay` while Lambda is still working. Fails at once when Lambda
    /// reports a failure, and when the wall-clock deadline passes, naming what was pending.
    fn poll_lambda_wait(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
        config: &FunctionConfiguration,
        resource_id: &str,
        operation: &str,
    ) -> Result<Option<AwsWorkerHandlerAction>> {
        let pending = match lambda_progress(config) {
            LambdaProgress::Ready => {
                self.wait_for_lambda_started_at = None;
                return Ok(None);
            }
            LambdaProgress::Failed(reason) => {
                self.wait_for_lambda_started_at = None;
                return Err(AlienError::new(ErrorData::CloudResourceFailed {
                    resource_id: resource_id.to_string(),
                    operation: operation.to_string(),
                    reason,
                }));
            }
            LambdaProgress::Pending(pending) => pending,
        };

        // The function as Lambda reports it covers a VPC being removed; the desired network
        // covers a VPC being added before Lambda reports it.
        let attached_to_vpc = config
            .vpc_config
            .as_ref()
            .and_then(|vpc| vpc.subnet_ids.as_ref())
            .is_some_and(|subnets| !subnets.is_empty())
            || self.get_vpc_config(ctx)?.is_some();
        let (limit_seconds, delay) = if attached_to_vpc {
            (VPC_LAMBDA_WAIT_SECONDS, Duration::from_secs(10))
        } else {
            (LAMBDA_WAIT_SECONDS, Duration::from_secs(3))
        };

        let started_at = *self.wait_for_lambda_started_at.get_or_insert_with(Utc::now);
        let waited_seconds = Utc::now().signed_duration_since(started_at).num_seconds();
        if waited_seconds >= limit_seconds {
            self.wait_for_lambda_started_at = None;
            return Err(AlienError::new(ErrorData::CloudResourceWaitTimeout {
                resource_id: resource_id.to_string(),
                operation: operation.to_string(),
                waited_seconds: waited_seconds.unsigned_abs(),
                limit_seconds: limit_seconds.unsigned_abs(),
                pending,
            }));
        }

        debug!(
            resource_id,
            operation,
            pending = %pending,
            waited_seconds,
            limit_seconds,
            "Lambda is still working, polling again"
        );
        Ok(Some(AwsWorkerHandlerAction::Stay {
            // Bounded by the wall-clock deadline above, not by a poll count: the stack steps
            // at the shortest delay any resource asks for, so counts run out early.
            max_times: None,
            suggested_delay: Some(delay),
        }))
    }

    /// Gets VPC configuration from the Network resource if one exists in the stack.
    ///
    /// If a Network resource exists (ID: "default-network"), this method retrieves
    /// the VPC ID, subnet IDs, and security group ID from the Network controller
    /// to configure the Lambda worker to run inside the VPC.
    ///
    /// Returns `None` if no Network resource exists in the stack.
    fn get_vpc_config(&self, ctx: &ResourceControllerContext<'_>) -> Result<Option<VpcConfig>> {
        // Check if the stack has a Network resource
        let network_id = "default-network";
        // Deletion uses an empty desired stack; the recorded dependency still owns
        // the VPC configuration until this worker has finished deleting.
        if !ctx.state.resources.contains_key(network_id) {
            return Ok(None);
        }

        // Get the Network controller state via require_dependency
        let network_ref = ResourceRef::new(Network::RESOURCE_TYPE, network_id.to_string());
        let network_state =
            ctx.require_dependency::<crate::network::AwsNetworkController>(&network_ref)?;

        // Only configure VPC if we have subnet IDs and a security group
        // For Lambda, we use private subnets (no public IP assignment)
        if network_state.private_subnet_ids.is_empty() {
            return Ok(None);
        }

        let security_group_ids = match &network_state.security_group_id {
            Some(sg) => vec![sg.clone()],
            None => vec![],
        };

        if security_group_ids.is_empty() {
            return Ok(None);
        }

        Ok(Some(
            VpcConfig::builder()
                .subnet_ids(network_state.private_subnet_ids.clone())
                .security_group_ids(security_group_ids)
                .build(),
        ))
    }

    /// The linked resources' binding variables as they would be rendered now, or `None` while
    /// any linked resource is not Running: a dependency in the middle of its own flow has not
    /// reached the value its dependents should see.
    async fn linked_binding_environment(
        &self,
        ctx: &ResourceControllerContext<'_>,
        worker_config: &Worker,
    ) -> Result<Option<HashMap<String, String>>> {
        Ok(linked_bindings::render_linked_bindings(
            ctx,
            &worker_config.runtime_binding_links(),
            &worker_config.id,
        )
        .await?
        .map(|rendered| rendered.variables))
    }

    /// The image URI for a create/update of the function, after checking that the exact
    /// image has reached the function's region. Fails closed before any Lambda write.
    async fn checked_function_image_uri(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
        config: &Worker,
        retry_state: AwsWorkerState,
    ) -> Result<CheckedImage> {
        let uri = Self::function_image_uri(ctx, config)?;
        let aws_cfg = ctx.get_aws_config()?;
        // The check needs the image's own region, so give it the URI before the region rewrite.
        let source = Self::function_source_image_uri(ctx, config)?;
        let presence = Self::ensure_image_replicated(ctx, aws_cfg, &source, &config.id).await?;
        Ok(
            match self.wait_for_image(presence, retry_state, &config.id)? {
                Some(wait) => CheckedImage::Waiting(wait),
                None => CheckedImage::Ready(uri),
            },
        )
    }

    /// The function's image URI before it is rewritten to the function's region.
    fn function_source_image_uri(
        ctx: &ResourceControllerContext<'_>,
        config: &Worker,
    ) -> Result<String> {
        let image_uri = match &config.code {
            alien_core::WorkerCode::Image { image } => image.clone(),
            alien_core::WorkerCode::Source { .. } => {
                return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                    message: "Worker is configured with source code for update, but only pre-built images are supported".to_string(),
                    resource_id: Some(config.id.clone()),
                }));
            }
        };
        Ok(
            if let Some(ref native_host) = ctx.deployment_config.native_image_host {
                alien_core::image_rewrite::resolve_native_image_uri(&image_uri, native_host)
                    .unwrap_or(image_uri)
            } else {
                image_uri
            },
        )
    }

    /// The image the function pulls in this install: the configured image, with a proxy URI
    /// resolved to the native ECR one and the ECR region matched to the function's.
    fn function_image_uri(ctx: &ResourceControllerContext<'_>, config: &Worker) -> Result<String> {
        let image_uri = Self::function_source_image_uri(ctx, config)?;
        Ok(Self::rewrite_ecr_region_if_needed(
            &image_uri,
            &ctx.get_aws_config()?.region,
        ))
    }

    /// The UpdateFunctionConfiguration an update of `current_config` sends for its function
    /// `aws_worker_name`.
    async fn configuration_update(
        &self,
        ctx: &ResourceControllerContext<'_>,
        current_config: &Worker,
        aws_worker_name: &str,
    ) -> Result<UpdateFunctionConfigurationRequest> {
        // Get the ServiceAccount for this worker's permission profile
        let service_account_id = format!("{}-sa", current_config.get_permissions());
        let service_account_ref = ResourceRef::new(
            alien_core::ServiceAccount::RESOURCE_TYPE,
            service_account_id.to_string(),
        );

        // Get the ServiceAccount's role ARN
        let service_account_state = ctx
            .require_dependency::<crate::service_account::AwsServiceAccountController>(
                &service_account_ref,
            )?;

        let role_arn = service_account_state
            .role_arn
            .as_deref()
            .ok_or_else(|| {
                AlienError::new(ErrorData::DependencyNotReady {
                    resource_id: current_config.id().to_string(),
                    dependency_id: service_account_id.to_string(),
                })
            })?
            .to_string();

        let final_env_vars = self
            .prepare_environment_variables(
                &current_config.environment,
                &current_config.links,
                ctx,
                aws_worker_name,
            )
            .await?;

        let lambda_environment = if !final_env_vars.is_empty() {
            Some(Environment::builder().variables(final_env_vars).build())
        } else {
            None
        };

        // Get VPC configuration if a Network resource exists
        let vpc_config = linked_containers::vpc_config(ctx, self.get_vpc_config(ctx)?).await?;

        Ok(UpdateFunctionConfigurationRequest::builder()
            .role(role_arn)
            .timeout(current_config.timeout_seconds as i32)
            .memory_size(current_config.memory_mb as i32)
            .maybe_environment(lambda_environment)
            .maybe_vpc_config(vpc_config)
            .build())
    }

    /// Hands `writes`, the Lambda requests this controller built for `worker`'s function
    /// `function` for one release, to the install's verifier, which checks them all against
    /// the signed release before it sends any, and sends them unchanged, in order.
    async fn write_through_verifier(
        &self,
        ctx: &ResourceControllerContext<'_>,
        statements: &alien_core::ReleaseStatements,
        worker: &str,
        function: &str,
        writes: Vec<verifier::CloudWrite>,
    ) -> Result<verifier::Written> {
        let lambda = ctx
            .service_provider
            .get_aws_lambda_client(ctx.get_aws_config()?)
            .await?;
        let verifier = verifier::LambdaVerifier::new(lambda, ctx.resource_prefix);
        let written = verifier::apply_write(
            &verifier,
            statements,
            ctx.deployment_config.signed_config.as_ref(),
            worker,
            writes,
            function,
        )
        .await?;
        info!(
            worker = %worker,
            release = written.release,
            "The verifier applied the controller's write"
        );
        Ok(written)
    }

    async fn prepare_environment_variables(
        &self,
        initial_env: &HashMap<String, String>,
        links: &[ResourceRef],
        ctx: &ResourceControllerContext<'_>,
        worker_name_for_error_logging: &str,
    ) -> Result<HashMap<String, String>> {
        let worker_config = ctx.desired_resource_config::<Worker>()?;

        // Get the worker's own binding params (may be None during initial creation)
        let self_binding_params = self.get_binding_params()?;

        let mut runtime_links = links.to_vec();
        for link in ctx
            .desired_resource_config::<Worker>()?
            .runtime_binding_links()
        {
            if !runtime_links.contains(&link) {
                runtime_links.push(link);
            }
        }
        let env_vars = EnvironmentVariableBuilder::try_new(initial_env)?
            .add_worker_runtime_env_vars(ctx, &worker_config.id, worker_config.timeout_seconds)?
            .add_linked_resources(&runtime_links, ctx, worker_name_for_error_logging)
            .await?
            .add_self_worker_binding(&worker_config.id, self_binding_params.as_ref())?
            .add_signed_values(ctx, &worker_config.id)
            .await?
            .build();

        Ok(env_vars)
    }

    /// Creates a controller in a ready state with mock values for testing purposes.
    #[cfg(feature = "test-utils")]
    pub fn mock_ready(worker_name: &str) -> Self {
        Self {
            applied_config: None,
            state: AwsWorkerState::Ready,
            arn: Some(format!(
                "arn:aws:lambda:us-east-1:123456789012:function:{}",
                worker_name
            )),
            url: Some(format!("https://abcd1234.lambda-url.us-east-1.on.aws/")),
            worker_name: Some(worker_name.to_string()),
            event_source_mappings: Vec::new(),
            fqdn: None,
            certificate_id: None,
            certificate_arn: None,
            api_id: None,
            integration_id: None,
            route_id: None,
            stage_name: None,
            api_mapping_id: None,
            rest_api_id: None,
            rest_root_resource_id: None,
            rest_proxy_resource_id: None,
            rest_deployment_id: None,
            rest_base_path: None,
            domain_name: None,
            domain_confirmed: false,
            domain_create_token: None,
            function_create_token: None,
            certificate_import_token: None,
            load_balancer: None,
            uses_custom_domain: false,
            certificate_issued_at: None,
            s3_permission_statement_ids: Vec::new(),
            eventbridge_rule_names: Vec::new(),
            eventbridge_permission_statement_ids: Vec::new(),
            delete_removed_something: false,
            replaced_sandbox_versions: Vec::new(),
            vpc_eni_wait_started_at: None,
            wait_for_lambda_started_at: None,
            wait_for_image_started_at: None,
            log_retention_days: Some(AWS_LOG_RETENTION_DAYS),
            log_group_denial: None,
            _internal_stay_count: None,
        }
    }
}

/// Time is cut into slots of this many seconds, and each worker compares its linked bindings
/// with its live environment in one slot out of every [`LINKED_BINDING_CHECK_SLOTS`]. The
/// comparison costs a GetFunction call, against Lambda's 100 per second per Region, so it runs on
/// a fraction of heartbeats rather than on each one.
const LINKED_BINDING_CHECK_SLOT_SECONDS: i64 = 30;
/// Prime, so a worker reaches its slot within this many heartbeats whatever the heartbeat
/// interval (30 s, the manager's 60 s, 90 s, ...), unless that interval is a multiple of
/// `LINKED_BINDING_CHECK_SLOTS * LINKED_BINDING_CHECK_SLOT_SECONDS` (330 s).
const LINKED_BINDING_CHECK_SLOTS: i64 = 11;

/// Whether `now` falls in this worker's comparison slot. The slot is derived from the worker's
/// name and the clock, so the cadence stores nothing and writes no state per heartbeat, and
/// workers in one account spread their reads.
fn binding_check_due(worker_name: &str, now: chrono::DateTime<Utc>) -> bool {
    // Tests open the slot explicitly, so heartbeat tests about something else never depend on
    // the clock.
    #[cfg(test)]
    {
        let _ = (worker_name, now);
        tests::FORCED_BINDING_CHECK.with(|forced| forced.get())
    }
    #[cfg(not(test))]
    binding_window_open(worker_name, now)
}

/// Whether a worker whose role was denied its log group calls retries them now: in the same
/// slot as the linked-binding comparison, about every 330 s, so a role without the grant does
/// not log a denial in CloudTrail on every heartbeat.
fn log_retention_retry_due(worker_name: &str, now: chrono::DateTime<Utc>) -> bool {
    #[cfg(test)]
    {
        let _ = (worker_name, now);
        tests::FORCED_LOG_RETENTION_RETRY.with(|forced| forced.get())
    }
    #[cfg(not(test))]
    binding_window_open(worker_name, now)
}

fn binding_window_open(worker_name: &str, now: chrono::DateTime<Utc>) -> bool {
    let offset = worker_name.bytes().fold(0i64, |hash, byte| {
        (hash * 31 + i64::from(byte)) % LINKED_BINDING_CHECK_SLOTS
    });
    (now.timestamp() / LINKED_BINDING_CHECK_SLOT_SECONDS).rem_euclid(LINKED_BINDING_CHECK_SLOTS)
        == offset
}

#[cfg(test)]
mod tests {
    //! # AWS Worker Controller Tests
    //!
    //! See `crate::core::controller_test` for a comprehensive guide on testing infrastructure controllers.
    thread_local! {
        /// Forces the linked-binding comparison window open or closed in tests.
        pub(super) static FORCED_BINDING_CHECK: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
        /// Forces the retry of denied log group calls open or closed in tests.
        pub(super) static FORCED_LOG_RETENTION_RETRY: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    use std::collections::HashMap;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };

    use alien_aws_clients::acm::{
        CertificateSummary, ImportCertificateResponse, ListCertificatesResponse, MockAcmApi, Tag,
    };
    use alien_aws_clients::apigateway::MockApiGatewayApi;
    use alien_aws_clients::apigatewayv2::{
        Api, ApiMapping, DomainName, DomainNameConfiguration, Integration, MockApiGatewayV2Api,
        Route, Stage,
    };
    use alien_aws_clients::cloudwatch_logs::MockCloudWatchLogsApi;
    use alien_aws_clients::ec2::{DescribeNetworkInterfacesResponse, Ec2Client, MockEc2Api};
    use alien_aws_clients::eventbridge::MockEventBridgeApi;
    use alien_aws_clients::iam::MockIamApi;
    use alien_aws_clients::lambda::{
        AddPermissionResponse, EventSourceMapping, FunctionConcurrency, FunctionConfiguration,
        GetFunctionResponse, ListEventSourceMappingsResponse, MockLambdaApi,
    };
    use alien_aws_clients::{AwsClientConfig, AwsClientConfigExt as _, AwsCredentialProvider};
    use alien_client_core::ErrorData as CloudClientErrorData;
    use alien_core::{
        AwsServiceOverrides, CertificateStatus, ClientConfig, DeploymentConfig, DnsRecordStatus,
        DomainMetadata, EnvironmentVariablesSnapshot, ExternalBindings, Network, NetworkSettings,
        Platform, PublicEndpointUrls, Resource, ResourceDefinition, ResourceDomainInfo,
        ResourceLifecycle, ResourceStatus, ServiceAccount, Stack, StackResourceState,
        StackSettings, StackState, Worker, WorkerCode, WorkerOutputs, WorkerPublicEndpoint,
    };
    use alien_error::AlienError;
    use httpmock::prelude::*;
    use rstest::rstest;

    use super::{concurrency_precedes_mappings, VPC_ENI_WAIT_SECONDS};
    use crate::core::aws_tag_scoped::logs_access_denied;
    use crate::core::controller_test::SingleControllerExecutor;
    use crate::core::verifier_test_support::{
        run_write, signed_release, signed_telemetry_config, CHANNEL,
    };
    use crate::core::{
        serialize_controller, MockPlatformServiceProvider, ResourceController, StackExecutor,
    };
    use crate::network::AwsNetworkController;
    use crate::service_account::AwsServiceAccountController;
    use crate::worker::{
        fixtures::*, readiness_probe::test_utils::create_readiness_probe_mock, AwsWorkerController,
        AwsWorkerState,
    };
    use alien_aws_clients::lambda::InvokeResponse;
    use alien_core::standard_resource_tags;
    use alien_core::StackSigning;

    #[tokio::test]
    async fn queue_rollout_updates_private_runtime_environment_on_batch_only_changes() {
        for enabled in [true, false] {
            let mut worker = function_with_queue_trigger();
            let mut previous = worker.clone();
            let batched = alien_core::WorkerTrigger::queue_batch(
                &test_queue(),
                alien_core::QueueBatchConfig {
                    max_messages: 8,
                    max_window_seconds: 5,
                },
            )
            .unwrap();
            if enabled {
                worker.triggers = vec![batched];
            } else {
                previous.triggers = vec![batched];
            }
            let mut lambda = MockLambdaApi::new();
            lambda
                .expect_get_function_environment()
                .returning(|_| Ok(HashMap::new()));
            lambda
                .expect_update_function_configuration()
                .times(1)
                .returning(move |_, request| {
                    let variables = request
                        .environment
                        .as_ref()
                        .unwrap()
                        .variables
                        .as_ref()
                        .unwrap();
                    assert_eq!(variables.contains_key("ALIEN_QUEUE_BATCH_CONFIG"), enabled);
                    assert_eq!(variables.contains_key("ALIEN_TEST_QUEUE_BINDING"), enabled);
                    Ok(create_successful_function_response("test-queue-func"))
                });
            let mut sqs = alien_aws_clients::sqs::MockSqsApi::new();
            sqs.expect_get_queue_attributes()
                .times(if enabled { 1 } else { 0 })
                .returning(|_, _| {
                    Ok(alien_aws_clients::sqs::GetQueueAttributesResponse {
                        get_queue_attributes_result:
                            alien_aws_clients::sqs::GetQueueAttributesResult {
                                attributes: vec![alien_aws_clients::sqs::Attribute {
                                    name: "VisibilityTimeout".into(),
                                    value: "43200".into(),
                                }],
                            },
                    })
                });
            let sqs = Arc::new(sqs);
            let mut provider = setup_mock_service_provider(Arc::new(lambda), None, None);
            Arc::get_mut(&mut provider)
                .unwrap()
                .expect_get_aws_sqs_client()
                .returning(move |_| Ok(sqs.clone()));
            let controller = AwsWorkerController {
                state: AwsWorkerState::UpdateConfigStart,
                ..AwsWorkerController::mock_ready("test-queue-func")
            };
            let restored = serde_json::from_value::<AwsWorkerController>(
                serde_json::to_value(controller).unwrap(),
            )
            .unwrap();
            let mut executor = SingleControllerExecutor::builder()
                .resource(worker)
                .previous_resource(previous)
                .controller(restored)
                .platform(Platform::Aws)
                .service_provider(provider)
                .with_test_dependencies()
                .with_dependency(
                    test_queue(),
                    crate::queue::aws::AwsQueueController {
                        state: crate::queue::aws::AwsQueueState::Ready,
                        queue_name: Some("physical-jobs".into()),
                        queue_url: Some(
                            "https://sqs.us-east-1.amazonaws.com/123456789012/physical-jobs".into(),
                        ),
                        ..Default::default()
                    },
                )
                .build()
                .await
                .unwrap();
            executor
                .step()
                .await
                .expect("batch-only change must update private worker environment");
            assert_eq!(
                executor
                    .internal_state::<AwsWorkerController>()
                    .unwrap()
                    .state,
                AwsWorkerState::UpdateConfigWaitForActive
            );
        }
    }

    #[tokio::test]
    async fn batch_enable_checks_setup_owned_queue_before_worker_mutation() {
        for setup_applied in [false, true] {
            let mut worker = function_with_queue_trigger();
            let previous = worker.clone();
            worker.triggers = vec![alien_core::WorkerTrigger::queue_batch(
                &test_queue(),
                alien_core::QueueBatchConfig {
                    max_messages: 8,
                    max_window_seconds: 5,
                },
            )
            .unwrap()];
            worker.code = alien_core::WorkerCode::Image {
                image: "registry.example.com/worker:new".into(),
            };
            let required = worker.timeout_seconds * 6 + 5;
            let mut sqs = alien_aws_clients::sqs::MockSqsApi::new();
            sqs.expect_get_queue_attributes()
                .times(1)
                .returning(move |_, _| {
                    Ok(alien_aws_clients::sqs::GetQueueAttributesResponse {
                        get_queue_attributes_result:
                            alien_aws_clients::sqs::GetQueueAttributesResult {
                                attributes: vec![alien_aws_clients::sqs::Attribute {
                                    name: "VisibilityTimeout".into(),
                                    value: (if setup_applied {
                                        required + 30
                                    } else {
                                        required - 5
                                    })
                                    .to_string(),
                                }],
                            },
                    })
                });
            // Frozen queues are never written; sufficient installed visibility permits only the Worker update.
            let mut lambda = MockLambdaApi::new();
            lambda
                .expect_update_function_code()
                .times(usize::from(setup_applied))
                .returning(|_, request| {
                    assert_eq!(request.image_uri, "registry.example.com/worker:new");
                    Ok(create_successful_function_response("test-queue-func"))
                });
            let sqs = Arc::new(sqs);
            let mut provider = setup_mock_service_provider(Arc::new(lambda), None, None);
            Arc::get_mut(&mut provider)
                .unwrap()
                .expect_get_aws_sqs_client()
                .returning(move |_| Ok(sqs.clone()));
            let controller = AwsWorkerController {
                state: AwsWorkerState::UpdateCodeStart,
                ..AwsWorkerController::mock_ready("test-queue-func")
            };
            let restored = serde_json::from_value::<AwsWorkerController>(
                serde_json::to_value(controller).unwrap(),
            )
            .unwrap();
            let mut executor = SingleControllerExecutor::builder()
                .resource(worker)
                .previous_resource(previous)
                .controller(restored)
                .platform(Platform::Aws)
                .service_provider(provider)
                .with_test_dependencies()
                .with_dependency(
                    test_queue(),
                    crate::queue::aws::AwsQueueController {
                        state: crate::queue::aws::AwsQueueState::Ready,
                        queue_name: Some("physical-jobs".into()),
                        queue_url: Some(
                            "https://sqs.us-east-1.amazonaws.com/123456789012/physical-jobs".into(),
                        ),
                        ..Default::default()
                    },
                )
                .dependency_lifecycle("test-queue", alien_core::ResourceLifecycle::Frozen)
                .build()
                .await
                .unwrap();
            if setup_applied {
                executor
                    .step()
                    .await
                    .expect("setup-updated Frozen queue permits code update");
                assert_eq!(
                    executor
                        .internal_state::<AwsWorkerController>()
                        .unwrap()
                        .state,
                    AwsWorkerState::UpdateCodeWaitForActive
                );
            } else {
                let error = executor
                    .step()
                    .await
                    .expect_err("setup must increase visibility first");
                assert!(error.to_string().contains("setup-owned"), "{error}");
                assert!(error.to_string().contains(&required.to_string()), "{error}");
            }
        }
    }

    #[test]
    fn concurrency_precedes_mappings_only_when_the_limit_rises_or_is_removed() {
        assert!(concurrency_precedes_mappings(Some(2), Some(16)));
        assert!(concurrency_precedes_mappings(Some(2), None));
        assert!(!concurrency_precedes_mappings(Some(16), Some(2)));
        assert!(!concurrency_precedes_mappings(None, Some(8)));
        assert!(!concurrency_precedes_mappings(Some(4), Some(4)));
        assert!(!concurrency_precedes_mappings(None, None));
    }

    /// Raising the limit must reach the function before the mappings ask for it; lowering it
    /// follows the mappings. The saved state is the one a deployment stuck on the old order holds
    /// (UpdateEventSourceMappings), so a retry after the upgrade takes the new order.
    #[rstest]
    #[case::raised(Some(2), Some(16), &["put:16", "mapping:Some(16)"])]
    #[case::lowered(Some(16), Some(2), &["mapping:Some(2)", "put:2"])]
    #[case::first_limit(None, Some(8), &["mapping:Some(8)", "put:8"])]
    #[case::removed(Some(8), None, &["delete", "mapping:None"])]
    #[case::unchanged(Some(4), Some(4), &["mapping:Some(4)"])]
    #[tokio::test]
    async fn queue_trigger_and_concurrency_updates_apply_in_a_safe_order(
        #[case] previous_limit: Option<u32>,
        #[case] desired_limit: Option<u32>,
        #[case] expected: &[&str],
    ) {
        let batch = alien_core::QueueBatchConfig {
            max_messages: 100,
            max_window_seconds: 10,
        };
        let mut worker = function_with_queue_trigger();
        worker.triggers =
            vec![alien_core::WorkerTrigger::queue_batch(&test_queue(), batch).unwrap()];
        let mut previous = worker.clone();
        previous.concurrency_limit = previous_limit;
        worker.concurrency_limit = desired_limit;

        let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let mapping = || {
            serde_json::from_value::<EventSourceMapping>(serde_json::json!({
                "UUID": "retained-id",
                "EventSourceArn": "arn:aws:sqs:us-east-1:123456789012:imported-a7d9-jobs",
                "FunctionArn": "arn:aws:lambda:us-east-1:123456789012:function:test-queue-func",
                "State": "Enabled",
            }))
            .expect("mapping")
        };
        let mut lambda = MockLambdaApi::new();
        lambda
            .expect_list_event_source_mappings()
            .returning(move |_| {
                Ok(ListEventSourceMappingsResponse {
                    event_source_mappings: Some(vec![mapping()]),
                    next_marker: None,
                })
            });
        let log = events.clone();
        lambda
            .expect_update_event_source_mapping()
            .returning(move |_, request| {
                log.lock().unwrap().push(format!(
                    "mapping:{:?}",
                    request.scaling_config.and_then(|s| s.maximum_concurrency)
                ));
                Ok(mapping())
            });
        let live = Arc::new(std::sync::Mutex::new(previous_limit));
        let state = live.clone();
        lambda
            .expect_get_function_concurrency()
            .returning(move |_| {
                Ok(alien_aws_clients::lambda::FunctionConcurrency {
                    reserved_concurrent_executions: *state.lock().unwrap(),
                })
            });
        let log = events.clone();
        let state = live.clone();
        lambda
            .expect_put_function_concurrency()
            .returning(move |_, limit| {
                *state.lock().unwrap() = Some(limit);
                log.lock().unwrap().push(format!("put:{limit}"));
                Ok(())
            });
        let log = events.clone();
        let state = live.clone();
        lambda
            .expect_delete_function_concurrency()
            .returning(move |_| {
                *state.lock().unwrap() = None;
                log.lock().unwrap().push("delete".to_string());
                Ok(())
            });
        let required = worker.timeout_seconds * 6 + 5;
        let mut sqs = alien_aws_clients::sqs::MockSqsApi::new();
        sqs.expect_get_queue_attributes().returning(move |_, _| {
            Ok(alien_aws_clients::sqs::GetQueueAttributesResponse {
                get_queue_attributes_result: alien_aws_clients::sqs::GetQueueAttributesResult {
                    attributes: vec![alien_aws_clients::sqs::Attribute {
                        name: "VisibilityTimeout".into(),
                        value: (required + 30).to_string(),
                    }],
                },
            })
        });
        let sqs = Arc::new(sqs);
        let mut provider = setup_mock_service_provider(Arc::new(lambda), None, None);
        Arc::get_mut(&mut provider)
            .unwrap()
            .expect_get_aws_sqs_client()
            .returning(move |_| Ok(sqs.clone()));
        let mut controller = AwsWorkerController::mock_ready("test-queue-func");
        controller.state = AwsWorkerState::UpdateEventSourceMappings;
        controller.event_source_mappings = vec!["retained-id".into()];
        let controller: AwsWorkerController =
            serde_json::from_value(serde_json::to_value(controller).unwrap()).unwrap();
        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .previous_resource(previous)
            .controller(controller)
            .platform(Platform::Aws)
            .service_provider(provider)
            .with_test_dependencies()
            .with_dependency(
                test_queue(),
                crate::queue::aws::AwsQueueController {
                    state: crate::queue::aws::AwsQueueState::Ready,
                    queue_name: Some("imported-a7d9-jobs".into()),
                    queue_url: Some(
                        "https://sqs.us-east-1.amazonaws.com/123456789012/imported-a7d9-jobs"
                            .into(),
                    ),
                    ..Default::default()
                },
            )
            .build()
            .await
            .unwrap();
        executor.step().await.expect("mappings step");
        executor.step().await.expect("concurrency step");
        assert_eq!(
            executor
                .internal_state::<AwsWorkerController>()
                .unwrap()
                .state,
            AwsWorkerState::Ready
        );
        assert_eq!(*events.lock().unwrap(), expected);
    }

    #[rstest::rstest]
    #[case::raise_not_applied(Some(2), Some(16), Some(2), "put:16")]
    #[case::removal_not_applied(Some(2), None, Some(2), "delete")]
    #[case::already_applied(Some(2), Some(16), Some(16), "")]
    #[tokio::test]
    async fn updating_concurrency_resumed_from_an_old_save_applies_what_is_missing(
        #[case] previous_limit: Option<u32>,
        #[case] desired_limit: Option<u32>,
        #[case] live_limit: Option<u32>,
        #[case] expected: &str,
    ) {
        let mut worker = function_with_queue_trigger();
        let mut previous = worker.clone();
        previous.concurrency_limit = previous_limit;
        worker.concurrency_limit = desired_limit;
        let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let mut lambda = MockLambdaApi::new();
        lambda
            .expect_get_function_concurrency()
            .returning(move |_| {
                Ok(alien_aws_clients::lambda::FunctionConcurrency {
                    reserved_concurrent_executions: live_limit,
                })
            });
        let log = events.clone();
        lambda
            .expect_put_function_concurrency()
            .returning(move |_, limit| {
                log.lock().unwrap().push(format!("put:{limit}"));
                Ok(())
            });
        let log = events.clone();
        lambda
            .expect_delete_function_concurrency()
            .returning(move |_| {
                log.lock().unwrap().push("delete".to_string());
                Ok(())
            });
        let provider = setup_mock_service_provider(Arc::new(lambda), None, None);
        let mut controller = AwsWorkerController::mock_ready("test-queue-func");
        controller.state = AwsWorkerState::UpdatingConcurrency;
        let controller: AwsWorkerController =
            serde_json::from_value(serde_json::to_value(controller).unwrap()).unwrap();
        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .previous_resource(previous)
            .controller(controller)
            .platform(Platform::Aws)
            .service_provider(provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        executor.step().await.expect("concurrency step");
        assert_eq!(
            executor
                .internal_state::<AwsWorkerController>()
                .unwrap()
                .state,
            AwsWorkerState::Ready
        );
        let expected: Vec<&str> = if expected.is_empty() {
            vec![]
        } else {
            vec![expected]
        };
        assert_eq!(*events.lock().unwrap(), expected);
    }

    #[tokio::test]
    async fn queue_mapping_updates_preserve_identity_and_reset_removed_settings() {
        for mode in 0..4 {
            let mut worker = function_with_queue_trigger();
            worker.concurrency_limit = Some(if mode == 1 { 1 } else { 8 });
            let mut previous = worker.clone();
            let batch = alien_core::QueueBatchConfig {
                max_messages: 10,
                max_window_seconds: 5,
            };
            if let alien_core::WorkerTrigger::Queue { batch: target, .. } = &mut worker.triggers[0]
            {
                *target = (mode != 1 && mode != 3).then_some(batch.clone());
            }
            if let alien_core::WorkerTrigger::Queue { batch: target, .. } =
                &mut previous.triggers[0]
            {
                *target = (mode != 0 && mode != 3).then_some(batch);
            }
            if mode == 2 {
                previous.concurrency_limit = Some(4);
            }
            let mapping = || {
                serde_json::from_value::<EventSourceMapping>(serde_json::json!({
                    "UUID": "retained-id",
                    "EventSourceArn": "arn:aws:sqs:us-east-1:123456789012:imported-a7d9-jobs",
                    "FunctionArn": "arn:aws:lambda:us-east-1:123456789012:function:test-queue-func",
                    "State": "Enabled",
                }))
                .expect("mapping")
            };
            let mut lambda = MockLambdaApi::new();
            lambda
                .expect_list_event_source_mappings()
                .times(if mode == 3 { 0 } else { 1 })
                .withf(|request| {
                    request.event_source_arn.as_deref()
                        == Some("arn:aws:sqs:us-east-1:123456789012:imported-a7d9-jobs")
                })
                .returning(move |_| {
                    Ok(ListEventSourceMappingsResponse {
                        event_source_mappings: Some(vec![mapping()]),
                        next_marker: None,
                    })
                });
            lambda
                .expect_update_event_source_mapping()
                .times(if mode == 3 { 0 } else { 1 })
                .withf(move |id, request| {
                    id == "retained-id"
                        && request.batch_size == Some(if mode == 1 { 1 } else { 10 })
                        && request.maximum_batching_window_in_seconds
                            == Some(if mode == 1 { 0 } else { 5 })
                        && request
                            .function_response_types
                            .as_ref()
                            .is_some_and(|types| {
                                if mode == 1 {
                                    types.is_empty()
                                } else {
                                    types == &["ReportBatchItemFailures"]
                                }
                            })
                        && request.scaling_config.as_ref().is_some_and(|scaling| {
                            scaling.maximum_concurrency == if mode == 1 { None } else { Some(8) }
                        })
                })
                .returning(move |_, _| Ok(mapping()));
            // Mode 2 raises the limit, which now reaches the function before the mappings.
            let live_limit = previous.concurrency_limit;
            lambda
                .expect_get_function_concurrency()
                .returning(move |_| {
                    Ok(alien_aws_clients::lambda::FunctionConcurrency {
                        reserved_concurrent_executions: live_limit,
                    })
                });
            lambda
                .expect_put_function_concurrency()
                .times(if mode == 2 { 1 } else { 0 })
                .returning(|_, _| Ok(()));
            lambda
                .expect_delete_event_source_mapping()
                .times(if mode == 3 { 0 } else { 1 })
                .withf(|id| id == "removed-id")
                .returning(move |_| Ok(mapping()));
            // No create expectation: retained subscriptions must never be replaced.
            let required = worker.timeout_seconds * 6 + 5;
            let visibility = Arc::new(std::sync::atomic::AtomicU32::new(required - 5));
            let observed_visibility = visibility.clone();
            let mut sqs = alien_aws_clients::sqs::MockSqsApi::new();
            sqs.expect_get_queue_attributes()
                .times(if mode == 0 {
                    2
                } else if mode == 2 {
                    1
                } else {
                    0
                })
                .returning(move |_, _| {
                    Ok(alien_aws_clients::sqs::GetQueueAttributesResponse {
                        get_queue_attributes_result:
                            alien_aws_clients::sqs::GetQueueAttributesResult {
                                attributes: vec![alien_aws_clients::sqs::Attribute {
                                    name: "VisibilityTimeout".into(),
                                    value: observed_visibility
                                        .load(std::sync::atomic::Ordering::SeqCst)
                                        .to_string(),
                                }],
                            },
                    })
                });
            sqs.expect_set_queue_attributes()
                .times(if mode == 0 || mode == 2 { 1 } else { 0 })
                .withf(move |_, request| {
                    request.attributes.get("VisibilityTimeout") == Some(&required.to_string())
                })
                .returning(move |_, _| {
                    visibility.store(required, std::sync::atomic::Ordering::SeqCst);
                    if mode == 0 {
                        Err(AlienError::new(CloudClientErrorData::InvalidInput {
                            message: "response lost after visibility was increased".into(),
                            field_name: None,
                        }))
                    } else {
                        Ok(())
                    }
                });
            let sqs = Arc::new(sqs);
            let mut provider = setup_mock_service_provider(Arc::new(lambda), None, None);
            Arc::get_mut(&mut provider)
                .unwrap()
                .expect_get_aws_sqs_client()
                .returning(move |_| Ok(sqs.clone()));
            let mut controller = AwsWorkerController::mock_ready("test-queue-func");
            controller.state = AwsWorkerState::UpdateEventSourceMappings;
            controller.event_source_mappings = vec!["retained-id".into(), "removed-id".into()];
            let restored = crate::core::deserialize_controller(
                serialize_controller(&controller).expect("checkpoint"),
            )
            .expect("restore");
            let queue = crate::queue::aws::AwsQueueController {
                state: crate::queue::aws::AwsQueueState::Ready,
                queue_name: Some("imported-a7d9-jobs".into()),
                queue_url: Some(
                    "https://sqs.us-east-1.amazonaws.com/123456789012/imported-a7d9-jobs".into(),
                ),
                ..Default::default()
            };
            let build = |controller: AwsWorkerController| {
                SingleControllerExecutor::builder()
                    .resource(worker.clone())
                    .previous_resource(previous.clone())
                    .controller(controller)
                    .platform(Platform::Aws)
                    .service_provider(provider.clone())
                    .with_test_dependencies()
                    .with_dependency(test_queue(), queue.clone())
                    .build()
            };
            let mut executor = build(
                restored
                    .as_any()
                    .downcast_ref::<AwsWorkerController>()
                    .unwrap()
                    .clone(),
            )
            .await
            .expect("executor");
            if mode == 0 {
                executor
                    .step()
                    .await
                    .expect_err("visibility response was lost before mapping mutation");
                let saved = executor.internal_state::<AwsWorkerController>().unwrap();
                assert_eq!(
                    saved.event_source_mappings,
                    vec!["retained-id", "removed-id"]
                );
                let mut restored: AwsWorkerController =
                    serde_json::from_value(serde_json::to_value(saved).unwrap()).unwrap();
                restored.state = AwsWorkerState::UpdateEventSourceMappings;
                executor = build(restored).await.expect("restore retry checkpoint");
            }
            executor
                .step()
                .await
                .expect("reconcile retained and removed sources");
            assert_eq!(
                executor
                    .internal_state::<AwsWorkerController>()
                    .expect("controller")
                    .event_source_mappings,
                if mode == 3 {
                    vec!["retained-id", "removed-id"]
                } else {
                    vec!["retained-id"]
                }
            );
        }
    }

    fn create_successful_function_response(worker_name: &str) -> FunctionConfiguration {
        FunctionConfiguration {
            function_name: Some(worker_name.to_string()),
            function_arn: Some(format!(
                "arn:aws:lambda:us-east-1:123456789012:function:{}",
                worker_name
            )),
            state: Some("Active".to_string()),
            last_update_status: Some("Successful".to_string()),
            ..Default::default()
        }
    }

    fn create_test_domain_metadata(resource_id: &str) -> DomainMetadata {
        let mut resources = HashMap::new();
        resources.insert(
            resource_id.to_string(),
            ResourceDomainInfo {
                fqdn: format!("{}.test.example.com", resource_id),
                certificate_id: "test-cert-id".to_string(),
                certificate_status: CertificateStatus::Issued,
                dns_status: DnsRecordStatus::Active,
                dns_error: None,
                certificate_chain: Some(
                    "-----BEGIN CERTIFICATE-----\nMIIBtest\n-----END CERTIFICATE-----\n"
                        .to_string(),
                ),
                private_key: Some(
                    "-----BEGIN RSA PRIVATE KEY-----\nMIIBtest\n-----END RSA PRIVATE KEY-----\n"
                        .to_string(),
                ),
                endpoints: HashMap::new(),
                aliases: Vec::new(),
                issued_at: Some("2024-01-01T00:00:00Z".to_string()),
            },
        );
        DomainMetadata {
            base_domain: "test.example.com".to_string(),
            public_subdomain: "test".to_string(),
            hosted_zone_id: "Z1234567890ABC".to_string(),
            resources,
        }
    }

    fn create_acm_mock_for_creation() -> Arc<MockAcmApi> {
        let mut mock_acm = MockAcmApi::new();
        mock_acm
            .expect_list_certificates()
            .returning(|_| Ok(ListCertificatesResponse::default()));
        mock_acm.expect_import_certificate().returning(|_| {
            Ok(ImportCertificateResponse {
                certificate_arn: "arn:aws:acm:us-east-1:123456789012:certificate/test-cert-id"
                    .to_string(),
            })
        });
        Arc::new(mock_acm)
    }

    fn create_acm_mock_for_creation_and_deletion() -> Arc<MockAcmApi> {
        let mut mock_acm = MockAcmApi::new();
        mock_acm
            .expect_list_certificates()
            .returning(|_| Ok(ListCertificatesResponse::default()));
        mock_acm.expect_import_certificate().returning(|_| {
            Ok(ImportCertificateResponse {
                certificate_arn: "arn:aws:acm:us-east-1:123456789012:certificate/test-cert-id"
                    .to_string(),
            })
        });
        mock_acm.expect_delete_certificate().returning(|_| Ok(()));
        Arc::new(mock_acm)
    }

    fn create_apigatewayv2_mock_for_creation() -> Arc<MockApiGatewayV2Api> {
        let mut mock_apigw = MockApiGatewayV2Api::new();
        mock_apigw.expect_create_api().returning(|_| {
            Ok(Api {
                api_id: Some("test-api-id".to_string()),
                api_endpoint: Some(
                    "https://test-api-id.execute-api.us-east-1.amazonaws.com".to_string(),
                ),
                name: None,
                protocol_type: None,
            })
        });
        mock_apigw.expect_create_integration().returning(|_, _| {
            Ok(Integration {
                integration_id: Some("test-integration-id".to_string()),
                integration_type: None,
                integration_uri: None,
            })
        });
        mock_apigw.expect_create_route().returning(|_, _| {
            Ok(Route {
                route_id: Some("test-route-id".to_string()),
                route_key: None,
            })
        });
        mock_apigw.expect_create_stage().returning(|_, _| {
            Ok(Stage {
                stage_name: Some("$default".to_string()),
                auto_deploy: None,
            })
        });
        mock_apigw.expect_create_domain_name().returning(|_| {
            Ok(DomainName {
                domain_name: Some("test.example.com".to_string()),
                domain_name_configurations: Some(vec![DomainNameConfiguration {
                    certificate_arn: "arn:aws:acm:us-east-1:123456789012:certificate/test-cert-id"
                        .to_string(),
                    endpoint_type: "REGIONAL".to_string(),
                    security_policy: "TLS_1_2".to_string(),
                    api_gateway_domain_name: Some(
                        "test.execute-api.us-east-1.amazonaws.com".to_string(),
                    ),
                    hosted_zone_id: Some("Z1D633PJN98FT9".to_string()),
                }]),
                tags: None,
            })
        });
        mock_apigw.expect_create_api_mapping().returning(|_, _| {
            Ok(ApiMapping {
                api_mapping_id: Some("test-mapping-id".to_string()),
                api_mapping_key: None,
                stage: None,
            })
        });
        Arc::new(mock_apigw)
    }

    fn create_apigatewayv2_mock_for_creation_and_deletion() -> Arc<MockApiGatewayV2Api> {
        let mut mock_apigw = MockApiGatewayV2Api::new();
        mock_apigw.expect_create_api().returning(|_| {
            Ok(Api {
                api_id: Some("test-api-id".to_string()),
                api_endpoint: Some(
                    "https://test-api-id.execute-api.us-east-1.amazonaws.com".to_string(),
                ),
                name: None,
                protocol_type: None,
            })
        });
        mock_apigw.expect_create_integration().returning(|_, _| {
            Ok(Integration {
                integration_id: Some("test-integration-id".to_string()),
                integration_type: None,
                integration_uri: None,
            })
        });
        mock_apigw.expect_create_route().returning(|_, _| {
            Ok(Route {
                route_id: Some("test-route-id".to_string()),
                route_key: None,
            })
        });
        mock_apigw.expect_create_stage().returning(|_, _| {
            Ok(Stage {
                stage_name: Some("$default".to_string()),
                auto_deploy: None,
            })
        });
        mock_apigw.expect_create_domain_name().returning(|_| {
            Ok(DomainName {
                domain_name: Some("test.example.com".to_string()),
                domain_name_configurations: Some(vec![DomainNameConfiguration {
                    certificate_arn: "arn:aws:acm:us-east-1:123456789012:certificate/test-cert-id"
                        .to_string(),
                    endpoint_type: "REGIONAL".to_string(),
                    security_policy: "TLS_1_2".to_string(),
                    api_gateway_domain_name: Some(
                        "test.execute-api.us-east-1.amazonaws.com".to_string(),
                    ),
                    hosted_zone_id: Some("Z1D633PJN98FT9".to_string()),
                }]),
                tags: None,
            })
        });
        mock_apigw.expect_create_api_mapping().returning(|_, _| {
            Ok(ApiMapping {
                api_mapping_id: Some("test-mapping-id".to_string()),
                api_mapping_key: None,
                stage: None,
            })
        });
        mock_apigw
            .expect_delete_api_mapping()
            .returning(|_, _| Ok(()));
        mock_apigw.expect_delete_domain_name().returning(|_| Ok(()));
        mock_apigw.expect_delete_api().returning(|_| Ok(()));
        Arc::new(mock_apigw)
    }

    fn setup_mock_client_for_creation_and_update(
        worker_name: &str,
        has_url: bool,
    ) -> Arc<MockLambdaApi> {
        let mut mock_lambda = MockLambdaApi::new();
        mock_lambda
            .expect_get_function_environment()
            .returning(|_| Ok(HashMap::new()));

        // Mock successful worker creation
        let worker_name = worker_name.to_string();
        let worker_name_for_create = worker_name.clone();
        mock_lambda
            .expect_create_function()
            .returning(move |_| Ok(create_successful_function_response(&worker_name_for_create)));

        // Mock worker status checks - first pending, then active
        let worker_name_for_get = worker_name.clone();
        mock_lambda
            .expect_get_function_configuration()
            .returning(move |_, _| Ok(create_successful_function_response(&worker_name_for_get)));

        // Mock API Gateway permission and self-binding env var update if public ingress
        if has_url {
            mock_lambda
                .expect_add_permission()
                .returning(|_, _| Ok(AddPermissionResponse { statement: None }));

            let worker_name_for_self_binding = worker_name.clone();
            mock_lambda
                .expect_update_function_configuration()
                .returning(move |_, _| {
                    Ok(create_successful_function_response(
                        &worker_name_for_self_binding,
                    ))
                });
        }

        // Mock concurrency operations (may or may not be called depending on worker config)
        mock_lambda
            .expect_get_function_concurrency()
            .returning(|_| {
                Ok(alien_aws_clients::lambda::FunctionConcurrency {
                    reserved_concurrent_executions: None,
                })
            });
        mock_lambda
            .expect_put_function_concurrency()
            .returning(|_, _| Ok(()));
        mock_lambda
            .expect_delete_function_concurrency()
            .returning(|_| Ok(()));

        // Mock successful updates
        let worker_name_for_code_update = worker_name.clone();
        mock_lambda
            .expect_update_function_code()
            .returning(move |_, _| {
                Ok(create_successful_function_response(
                    &worker_name_for_code_update,
                ))
            });

        if !has_url {
            let worker_name_for_config_update = worker_name.clone();
            mock_lambda
                .expect_get_function_environment()
                .returning(|_| Ok(HashMap::new()));
            mock_lambda
                .expect_update_function_configuration()
                .returning(move |_, _| {
                    Ok(create_successful_function_response(
                        &worker_name_for_config_update,
                    ))
                });
        }

        Arc::new(mock_lambda)
    }

    fn setup_mock_client_for_creation_and_deletion(
        worker_name: &str,
        has_url: bool,
    ) -> Arc<MockLambdaApi> {
        let mut mock_lambda = MockLambdaApi::new();

        // Mock successful worker creation
        let worker_name = worker_name.to_string();
        let worker_name_for_create = worker_name.clone();
        mock_lambda
            .expect_create_function()
            .returning(move |_| Ok(create_successful_function_response(&worker_name_for_create)));

        // Mock worker status checks
        let worker_name_for_get = worker_name.clone();
        mock_lambda
            .expect_get_function_configuration()
            .returning(move |_, _| Ok(create_successful_function_response(&worker_name_for_get)))
            .times(1); // Only for creation flow

        // Mock API Gateway permission and self-binding env var update if public ingress
        if has_url {
            mock_lambda
                .expect_add_permission()
                .returning(|_, _| Ok(AddPermissionResponse { statement: None }));

            // Mock update_function_configuration for self-binding env var update
            let worker_name_for_config_update = worker_name.clone();
            mock_lambda
                .expect_get_function_environment()
                .returning(|_| Ok(HashMap::new()));
            mock_lambda
                .expect_update_function_configuration()
                .returning(move |_, _| {
                    Ok(create_successful_function_response(
                        &worker_name_for_config_update,
                    ))
                });
        }

        // Mock concurrency operations (may or may not be called depending on worker config)
        mock_lambda
            .expect_get_function_concurrency()
            .returning(|_| {
                Ok(alien_aws_clients::lambda::FunctionConcurrency {
                    reserved_concurrent_executions: None,
                })
            });
        mock_lambda
            .expect_put_function_concurrency()
            .returning(|_, _| Ok(()));
        mock_lambda
            .expect_delete_function_concurrency()
            .returning(|_| Ok(()));

        // Mock successful worker deletion
        mock_lambda
            .expect_delete_function()
            .returning(|_, _| Ok(()));

        // Mock worker not found during deletion check
        mock_lambda
            .expect_get_function_configuration()
            .returning(|_, _| {
                Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceNotFound {
                        resource_type: "Worker".to_string(),
                        resource_name: "test-worker".to_string(),
                    },
                ))
            });

        Arc::new(mock_lambda)
    }

    fn setup_mock_client_for_best_effort_deletion(
        _worker_name: &str,
        function_missing: bool,
    ) -> Arc<MockLambdaApi> {
        let mut mock_lambda = MockLambdaApi::new();

        // Mock worker deletion (might fail if worker missing)
        if function_missing {
            mock_lambda.expect_delete_function().returning(|_, _| {
                Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceNotFound {
                        resource_type: "Worker".to_string(),
                        resource_name: "test-worker".to_string(),
                    },
                ))
            });
        } else {
            mock_lambda
                .expect_delete_function()
                .returning(|_, _| Ok(()));
        }

        // Always return not found for final status check
        mock_lambda
            .expect_get_function_configuration()
            .returning(|_, _| {
                Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceNotFound {
                        resource_type: "Worker".to_string(),
                        resource_name: "test-worker".to_string(),
                    },
                ))
            });

        Arc::new(mock_lambda)
    }

    fn create_aws_iam_mock_for_resource_permissions() -> Arc<MockIamApi> {
        let mut mock_iam = MockIamApi::new();
        mock_iam
            .expect_put_role_policy()
            .returning(|_, _, _| Ok(()));
        Arc::new(mock_iam)
    }

    /// CloudWatch Logs mock that accepts the log group a create makes.
    fn create_logs_mock_accepting_log_groups() -> Arc<MockCloudWatchLogsApi> {
        let mut mock_logs = MockCloudWatchLogsApi::new();
        mock_logs.expect_create_log_group().returning(|_| Ok(()));
        mock_logs
            .expect_put_retention_policy()
            .returning(|_| Ok(()));
        mock_logs.expect_delete_log_group().returning(|_| Ok(()));
        Arc::new(mock_logs)
    }

    fn setup_mock_service_provider(
        mock_lambda: Arc<MockLambdaApi>,
        mock_acm: Option<Arc<MockAcmApi>>,
        mock_apigw: Option<Arc<MockApiGatewayV2Api>>,
    ) -> Arc<MockPlatformServiceProvider> {
        setup_mock_service_provider_with_logs(
            mock_lambda,
            mock_acm,
            mock_apigw,
            create_logs_mock_accepting_log_groups(),
        )
    }

    fn setup_mock_service_provider_with_logs(
        mock_lambda: Arc<MockLambdaApi>,
        mock_acm: Option<Arc<MockAcmApi>>,
        mock_apigw: Option<Arc<MockApiGatewayV2Api>>,
        mock_logs: Arc<MockCloudWatchLogsApi>,
    ) -> Arc<MockPlatformServiceProvider> {
        let mut mock_provider = MockPlatformServiceProvider::new();

        mock_provider
            .expect_get_aws_lambda_client()
            .returning(move |_| Ok(mock_lambda.clone()));
        mock_provider
            .expect_get_aws_logs_client()
            .returning(move |_| Ok(mock_logs.clone()));

        let mut ec2 = MockEc2Api::new();
        ec2.expect_describe_network_interfaces().returning(|_| {
            Ok(DescribeNetworkInterfacesResponse {
                network_interface_set: None,
                next_token: None,
            })
        });
        let ec2 = Arc::new(ec2);
        mock_provider
            .expect_get_aws_ec2_client()
            .returning(move |_| Ok(ec2.clone()));

        // Mock IAM client for resource-scoped permissions (ApplyingResourcePermissions state)
        let mock_iam = create_aws_iam_mock_for_resource_permissions();
        mock_provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(mock_iam.clone()));

        if let Some(acm) = mock_acm {
            mock_provider
                .expect_get_aws_acm_client()
                .returning(move |_| Ok(acm.clone()));
        }

        if let Some(apigw) = mock_apigw {
            mock_provider
                .expect_get_aws_apigatewayv2_client()
                .returning(move |_| Ok(apigw.clone()));
        }

        Arc::new(mock_provider)
    }

    /// Sets up all mocks for a worker test, including Lambda, ACM, and API Gateway.
    ///
    /// Returns `(mock_provider, optional_mock_server, optional_domain_metadata, optional_public_urls)`.
    /// For public workers, `domain_metadata` and `public_urls` must be set on the executor builder.
    /// When a readiness probe is configured, `public_urls` overrides the FQDN URL so the probe
    /// hits the local mock HTTP server instead.
    fn setup_mocks_for_function(
        worker: &Worker,
        worker_name: &str,
        for_deletion: bool,
    ) -> (
        Arc<MockPlatformServiceProvider>,
        Option<MockServer>,
        Option<DomainMetadata>,
        Option<PublicEndpointUrls>,
    ) {
        let has_url = !worker.public_endpoints.is_empty();
        let needs_readiness_probe = has_url && worker.readiness_probe.is_some();

        // Set up mock server for readiness probe if needed
        let mock_server = if needs_readiness_probe {
            Some(create_readiness_probe_mock(worker))
        } else {
            None
        };

        // Set up Lambda client mock (same for both flows; URL config calls are removed)
        let lambda_mock = if for_deletion {
            setup_mock_client_for_creation_and_deletion(worker_name, has_url)
        } else {
            setup_mock_client_for_creation_and_update(worker_name, has_url)
        };

        // Set up ACM and API Gateway mocks for public workers
        let (acm_mock, apigw_mock, domain_metadata, public_endpoints) = if has_url {
            let dm = create_test_domain_metadata(&worker.id);
            let acm = if for_deletion {
                create_acm_mock_for_creation_and_deletion()
            } else {
                create_acm_mock_for_creation()
            };
            let apigw = if for_deletion {
                create_apigatewayv2_mock_for_creation_and_deletion()
            } else {
                create_apigatewayv2_mock_for_creation()
            };
            // For readiness probe tests, override the FQDN URL with the mock server URL
            let pub_endpoints = mock_server.as_ref().map(|server| {
                HashMap::from([(
                    worker.id.clone(),
                    HashMap::from([("api".to_string(), server.base_url())]),
                )])
            });
            (Some(acm), Some(apigw), Some(dm), pub_endpoints)
        } else {
            (None, None, None, None)
        };

        let mock_provider = setup_mock_service_provider(lambda_mock, acm_mock, apigw_mock);

        (
            mock_provider,
            mock_server,
            domain_metadata,
            public_endpoints,
        )
    }

    /// A worker with two public endpoints reports its first declared endpoint's URL in
    /// every run, whatever order the deployment config's endpoint URL map iterates in.
    #[tokio::test]
    async fn worker_reports_first_declared_endpoint_url_in_every_run() {
        for _ in 0..16 {
            let mut worker = function_public_ingress();
            worker.public_endpoints.push(WorkerPublicEndpoint {
                name: "admin".to_string(),
                host_label: Some("admin".to_string()),
                wildcard_subdomains: false,
            });
            let worker_name = format!("test-{}", worker.id);
            let (mock_provider, _mock_server, domain_metadata, _) =
                setup_mocks_for_function(&worker, &worker_name, false);
            // A fresh map per run gets its own hash seed, as a newly loaded deployment
            // config does, so its iteration order varies between runs.
            let urls = HashMap::from([(
                worker.id.clone(),
                HashMap::from([
                    ("api".to_string(), "https://api.example.test".to_string()),
                    (
                        "admin".to_string(),
                        "https://admin.example.test".to_string(),
                    ),
                ]),
            )]);
            let mut executor = SingleControllerExecutor::builder()
                .resource(worker)
                .controller(AwsWorkerController::default())
                .platform(Platform::Aws)
                .service_provider(mock_provider)
                .domain_metadata(domain_metadata.expect("public worker has domain metadata"))
                .public_endpoints(urls)
                .with_test_dependencies()
                .build()
                .await
                .expect("executor builds");

            executor
                .run_until_terminal()
                .await
                .expect("create flow completes");
            assert_eq!(executor.status(), ResourceStatus::Running);
            let outputs = executor.outputs().expect("worker has outputs");
            let outputs = outputs
                .downcast_ref::<WorkerOutputs>()
                .expect("worker outputs");
            assert_eq!(
                outputs.public_endpoints["default"].url,
                "https://api.example.test"
            );
        }
    }

    // ─────────────── CREATE AND DELETE FLOW TESTS ────────────────────

    #[rstest]
    #[case::basic(basic_function(), false)]
    #[case::env_vars(function_with_env_vars(), false)]
    #[case::storage_link(function_with_storage_link(), false)]
    #[case::env_and_storage(function_with_env_and_storage(), false)]
    #[case::multiple_storages(function_with_multiple_storages(), false)]
    #[case::public_ingress(function_public_ingress(), true)]
    #[case::private_ingress(function_private_ingress(), false)]
    #[case::concurrency(function_with_concurrency(), false)]
    #[case::custom_config(function_custom_config(), false)]
    #[case::readiness_probe(function_with_readiness_probe(), true)]
    #[case::complete_test(function_complete_test(), true)]
    #[tokio::test]
    async fn test_create_and_delete_flow_succeeds(#[case] worker: Worker, #[case] _has_url: bool) {
        let worker_name = format!("test-{}", worker.id);
        let (mock_provider, _mock_server, domain_metadata, public_endpoints) =
            setup_mocks_for_function(&worker, &worker_name, true);

        let mut builder = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(mock_provider)
            .with_test_dependencies();

        if let Some(dm) = domain_metadata {
            builder = builder.domain_metadata(dm);
        }
        if let Some(urls) = public_endpoints {
            builder = builder.public_endpoints(urls);
        }

        let mut executor = builder.build().await.unwrap();

        // Run create flow
        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Running);
        let delays = executor.take_suggested_delays();
        // Lambda creation is asynchronous, so create polls until the function is active.
        assert!(
            !delays.is_empty(),
            "AWS worker create should poll at least once"
        );
        crate::core::controller_test::assert_polling_delays(
            &delays,
            std::time::Duration::from_secs(1),
            "AWS worker create",
        );

        // Verify outputs are available
        let outputs = executor.outputs().unwrap();
        let function_outputs = outputs.downcast_ref::<WorkerOutputs>().unwrap();
        assert!(function_outputs.identifier.is_some());
        assert!(function_outputs.worker_name.starts_with("test-"));

        // Delete the worker
        executor.delete().unwrap();

        // Run delete flow
        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Deleted);
        // Lambda deletion completes in the call, so delete may not poll at all.
        crate::core::controller_test::assert_polling_delays(
            &executor.take_suggested_delays(),
            std::time::Duration::from_secs(1),
            "AWS worker delete",
        );

        // Verify outputs are no longer available
        assert!(executor.outputs().is_none());
    }

    // ─────────────── UPDATE FLOW TESTS ────────────────────────────────

    /// A worker created while the management role could not set its log
    /// group's retention gets it on the next update.
    #[tokio::test]
    async fn test_update_sets_log_retention_on_the_existing_group() {
        let worker_id = "test-update-worker".to_string();
        let mut from_function = basic_function();
        from_function.id = worker_id.clone();
        let mut to_function = function_with_env_vars();
        to_function.id = worker_id.clone();
        let worker_name = format!("test-{worker_id}");
        let calls = Arc::new(Mutex::new(Vec::new()));

        let mut mock_logs = MockCloudWatchLogsApi::new();
        let create_calls = calls.clone();
        mock_logs
            .expect_create_log_group()
            .times(1)
            .returning(move |request| {
                create_calls
                    .lock()
                    .unwrap()
                    .push(format!("CreateLogGroup {}", request.log_group_name));
                Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceConflict {
                        resource_type: "CloudWatch Logs log group".to_string(),
                        resource_name: request.log_group_name,
                        message: "The specified log group already exists".to_string(),
                    },
                ))
            });
        let retention_calls = calls.clone();
        mock_logs
            .expect_put_retention_policy()
            .times(1)
            .returning(move |request| {
                retention_calls.lock().unwrap().push(format!(
                    "PutRetentionPolicy {} {}",
                    request.log_group_name, request.retention_in_days
                ));
                Ok(())
            });
        let mock_provider = setup_mock_service_provider_with_logs(
            setup_mock_client_for_creation_and_update(&worker_name, false),
            None,
            None,
            Arc::new(mock_logs),
        );

        let mut executor = SingleControllerExecutor::builder()
            .resource(from_function)
            .controller(AwsWorkerController::mock_ready(&worker_name))
            .platform(Platform::Aws)
            .service_provider(mock_provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        executor.update(to_function).unwrap();
        executor.run_until_terminal().await.unwrap();

        assert_eq!(executor.status(), ResourceStatus::Running);
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                format!("CreateLogGroup /aws/lambda/{worker_name}"),
                format!("PutRetentionPolicy /aws/lambda/{worker_name} 365"),
            ]
        );
    }

    #[rstest]
    #[case::basic_to_env(basic_function(), function_with_env_vars())]
    #[case::env_to_storage(function_with_env_vars(), function_with_storage_link())]
    #[case::storage_to_custom(function_with_storage_link(), function_custom_config())]
    #[case::custom_to_public(function_custom_config(), function_public_ingress())]
    #[case::public_to_complete(function_public_ingress(), function_complete_test())]
    #[case::complete_to_basic(function_complete_test(), basic_function())]
    #[tokio::test]
    async fn test_update_flow_succeeds(#[case] from_function: Worker, #[case] to_function: Worker) {
        // Ensure both workers have the same ID for valid updates
        let worker_id = "test-update-worker".to_string();
        let mut from_function = from_function;
        from_function.id = worker_id.clone();

        let mut to_function = to_function;
        to_function.id = worker_id.clone();

        let worker_name = format!("test-{}", worker_id);
        let (mock_provider, mock_server, domain_metadata, public_endpoints) =
            setup_mocks_for_function(&to_function, &worker_name, false);

        // Start with the "from" worker in Ready state
        let mut ready_controller = AwsWorkerController::mock_ready(&worker_name);

        // If the target worker has a readiness probe, update the controller URL to point to mock server
        if to_function.readiness_probe.is_some() && !to_function.public_endpoints.is_empty() {
            if let Some(ref server) = mock_server {
                ready_controller.url = Some(server.base_url());
            }
        }

        let mut builder = SingleControllerExecutor::builder()
            .resource(from_function)
            .controller(ready_controller)
            .platform(Platform::Aws)
            .service_provider(mock_provider)
            .with_test_dependencies();

        if let Some(dm) = domain_metadata {
            builder = builder.domain_metadata(dm);
        }
        if let Some(urls) = public_endpoints {
            builder = builder.public_endpoints(urls);
        }

        let mut executor = builder.build().await.unwrap();

        // Ensure we start in Running state
        assert_eq!(executor.status(), ResourceStatus::Running);

        // Update to the new worker
        let target_is_public = !to_function.public_endpoints.is_empty();
        executor.update(to_function).unwrap();

        // Run the update flow
        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Running);

        let outputs = executor.outputs().unwrap();
        let function_outputs = outputs.downcast_ref::<WorkerOutputs>().unwrap();
        if target_is_public {
            let url = function_outputs
                .public_endpoints
                .get("default")
                .expect("default public endpoint")
                .url
                .as_str();
            assert!(url.starts_with("http://") || url.starts_with("https://"));
            assert!(!url.contains("lambda-url"));
        }
    }

    // ─────────────── BEST EFFORT DELETION TESTS ───────────────────────

    #[rstest]
    #[case::basic(basic_function(), false)]
    #[case::public_with_missing_function(function_public_ingress(), true)]
    #[case::public(function_public_ingress(), false)]
    #[case::private_with_missing_function(function_private_ingress(), true)]
    #[tokio::test]
    async fn test_best_effort_deletion_when_resources_missing(
        #[case] worker: Worker,
        #[case] function_missing: bool,
    ) {
        let worker_name = format!("test-{}", worker.id);
        let has_url = !worker.public_endpoints.is_empty();
        let mock_lambda =
            setup_mock_client_for_best_effort_deletion(&worker_name, function_missing);
        let mock_provider = setup_mock_service_provider(mock_lambda, None, None);

        // Start with a ready controller
        let mut ready_controller = AwsWorkerController::mock_ready(&worker_name);
        if has_url {
            ready_controller.url =
                Some("https://example.execute-api.us-east-1.amazonaws.com".to_string());
        }

        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(ready_controller)
            .platform(Platform::Aws)
            .service_provider(mock_provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();

        // Ensure we start in Running state
        assert_eq!(executor.status(), ResourceStatus::Running);

        // Delete the worker
        executor.delete().unwrap();

        // Run the delete flow - it should succeed even when resources are missing
        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Deleted);

        // Verify outputs are no longer available
        assert!(executor.outputs().is_none());
    }

    /// A ready basic worker with one schedule rule, deleted with `eventbridge` as the
    /// EventBridge client. Returns the executor after the delete flow stopped.
    async fn delete_worker_with_schedule_rule(
        eventbridge: MockEventBridgeApi,
    ) -> (SingleControllerExecutor, crate::error::Result<()>) {
        let worker = basic_function();
        let worker_name = format!("test-{}", worker.id);
        let mut mock_provider = MockPlatformServiceProvider::new();
        let mock_lambda = setup_mock_client_for_best_effort_deletion(&worker_name, false);
        mock_provider
            .expect_get_aws_lambda_client()
            .returning(move |_| Ok(mock_lambda.clone()));
        let mock_logs = create_logs_mock_accepting_log_groups();
        mock_provider
            .expect_get_aws_logs_client()
            .returning(move |_| Ok(mock_logs.clone()));
        let eventbridge = Arc::new(eventbridge);
        mock_provider
            .expect_get_aws_eventbridge_client()
            .returning(move |_| Ok(eventbridge.clone()));

        let mut ready_controller = AwsWorkerController::mock_ready(&worker_name);
        ready_controller.eventbridge_rule_names = vec![format!("{worker_name}-cron-0")];

        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(ready_controller)
            .platform(Platform::Aws)
            .service_provider(Arc::new(mock_provider))
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        executor.delete().unwrap();
        let result = executor.run_until_terminal().await;
        (executor, result)
    }

    /// RemoveTargets answers HTTP 200 even when it could not remove a target. The rule then
    /// keeps invoking the function, so the delete must stop with the rule still recorded and
    /// not try to delete a rule that still has a target.
    #[tokio::test]
    async fn test_delete_stops_when_a_schedule_target_is_not_removed() {
        let mut eventbridge = MockEventBridgeApi::new();
        eventbridge
            .expect_remove_targets()
            .withf(|rule, ids| rule == "test-basic-func-cron-0" && *ids == ["1"])
            .returning(|rule, _| {
                Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceConflict {
                        message: "RemoveTargets failed for target '1'".to_string(),
                        resource_type: "Rule".to_string(),
                        resource_name: rule.to_string(),
                    },
                ))
            });
        eventbridge.expect_delete_rule().times(0);

        let (executor, result) = delete_worker_with_schedule_rule(eventbridge).await;

        let error = result.expect_err("a schedule target that is still there must fail the delete");
        assert_eq!(error.code, "CLOUD_PLATFORM_ERROR");
        assert!(error.retryable, "a concurrent modification is retryable");
        assert_eq!(executor.status(), ResourceStatus::Deleting);
        let controller = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(
            controller.eventbridge_rule_names,
            ["test-basic-func-cron-0"],
            "the rule must stay recorded so the retry deletes it"
        );
    }

    #[tokio::test]
    async fn test_delete_removes_schedule_target_then_rule() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut eventbridge = MockEventBridgeApi::new();
        let recorded = calls.clone();
        eventbridge
            .expect_remove_targets()
            .times(1)
            .returning(move |rule, _| {
                recorded
                    .lock()
                    .unwrap()
                    .push(format!("RemoveTargets {rule}"));
                Ok(())
            });
        let recorded = calls.clone();
        eventbridge
            .expect_delete_rule()
            .times(1)
            .returning(move |rule| {
                recorded.lock().unwrap().push(format!("DeleteRule {rule}"));
                Ok(())
            });

        let (executor, result) = delete_worker_with_schedule_rule(eventbridge).await;

        result.expect("delete should finish");
        assert_eq!(executor.status(), ResourceStatus::Deleted);
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "RemoveTargets test-basic-func-cron-0",
                "DeleteRule test-basic-func-cron-0"
            ]
        );
    }

    fn add_recorded_test_network(state: &mut StackState) {
        let mut network = AwsNetworkController::mock_ready("vpc-test", 2);
        network.transition_to_delete_start().unwrap();
        state.resources.insert(
            "default-network".into(),
            StackResourceState::builder()
                .resource_type(Network::RESOURCE_TYPE.to_string())
                .status(ResourceStatus::Deleting)
                .config(Resource::new(
                    Network::new("default-network".into())
                        .settings(NetworkSettings::UseDefault)
                        .build(),
                ))
                .lifecycle(ResourceLifecycle::Frozen)
                .dependencies(vec![])
                .internal_state(serialize_controller(&network).unwrap())
                .build(),
        );
    }

    fn existing_vpc_settings() -> StackSettings {
        StackSettings {
            network: Some(NetworkSettings::ByoVpcAws {
                vpc_id: "vpc-test".into(),
                public_subnet_ids: vec![],
                private_subnet_ids: vec!["subnet-test".into()],
                security_group_ids: vec!["sg-test".into()],
            }),
            ..Default::default()
        }
    }

    #[rstest]
    #[case::bare("", true)]
    #[case::uuid("-12345678-1234-1234-1234-123456789abc", true)]
    #[case::sibling("-v2", false)]
    #[case::sibling_uuid("-v2-12345678-1234-1234-1234-123456789abc", false)]
    #[case::invalid_uuid("-12345678-1234-1234-1234-123456789abz", false)]
    #[case::trailing_text("-12345678-1234-1234-1234-123456789abc-extra", false)]
    #[tokio::test]
    async fn eni_wait_matches_only_the_exact_function(
        #[case] suffix: &'static str,
        #[case] should_wait: bool,
    ) {
        let mut ec2 = MockEc2Api::new();
        ec2.expect_describe_network_interfaces()
            .times(1)
            .withf(|request| {
                let filters = request.filters.as_ref().unwrap();
                filters.len() == 3
                    && filters
                        .iter()
                        .any(|f| f.name == "interface-type" && f.values == ["lambda", "interface"])
                    && [
                        ("description", "AWS Lambda VPC ENI-test-basic-func*"),
                        ("vpc-id", "vpc-test"),
                    ]
                    .iter()
                    .all(|(name, value)| {
                        filters
                            .iter()
                            .any(|f| f.name == *name && f.values == [*value])
                    })
            })
            .returning(move |_| {
                Ok(serde_json::from_value(serde_json::json!({
                    "networkInterfaceSet": { "item": [{
                        "networkInterfaceId": "eni-test",
                        "description": format!("AWS Lambda VPC ENI-test-basic-func{suffix}"),
                        "status": "available"
                    }] }
                }))
                .unwrap())
            });
        let ec2 = Arc::new(ec2);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_ec2_client()
            .returning(move |_| Ok(ec2.clone()));
        let mut executor = SingleControllerExecutor::builder()
            .resource(basic_function())
            .controller(AwsWorkerController {
                state: AwsWorkerState::WaitingForVpcEnisReleased,
                ..Default::default()
            })
            .platform(Platform::Aws)
            .stack_settings(existing_vpc_settings())
            .with_dependency(
                Network::new("default-network".into())
                    .settings(NetworkSettings::UseDefault)
                    .build(),
                AwsNetworkController::mock_ready("vpc-test", 2),
            )
            .service_provider(Arc::new(provider))
            .build()
            .await
            .unwrap();
        executor.step().await.unwrap();
        assert_eq!(
            executor
                .internal_state::<AwsWorkerController>()
                .unwrap()
                .state,
            if should_wait {
                AwsWorkerState::WaitingForVpcEnisReleased
            } else {
                AwsWorkerState::DeletingCertificate
            }
        );
    }

    #[rstest]
    #[case::no_network(false)]
    #[case::default_network_without_vpc_attachment(true)]
    #[tokio::test]
    async fn eni_wait_skips_workers_without_vpc_configuration(#[case] default_network: bool) {
        // No provider expectations: neither case should call EC2.
        let mut builder = SingleControllerExecutor::builder()
            .resource(basic_function())
            .controller(AwsWorkerController {
                state: AwsWorkerState::WaitingForVpcEnisReleased,
                ..Default::default()
            })
            .platform(Platform::Aws)
            .service_provider(Arc::new(MockPlatformServiceProvider::new()));
        if default_network {
            builder = builder
                .stack_settings(StackSettings {
                    network: Some(NetworkSettings::UseDefault),
                    ..Default::default()
                })
                .with_dependency(
                    Network::new("default-network".into())
                        .settings(NetworkSettings::UseDefault)
                        .build(),
                    AwsNetworkController::mock_byo_vpc_ready("vpc-test", vec![], vec![], None),
                );
        }
        let mut executor = builder.build().await.unwrap();
        executor.step().await.unwrap();
        assert_eq!(
            executor
                .internal_state::<AwsWorkerController>()
                .unwrap()
                .state,
            AwsWorkerState::DeletingCertificate
        );
    }

    #[rstest]
    #[case::existing_wait(false, 2690, true)]
    #[case::existing_timeout(false, 2700, true)]
    #[case::existing_released(false, 0, false)]
    #[case::runtime_owned_wait(true, 2690, true)]
    #[case::runtime_owned_timeout(true, 2700, true)]
    #[case::runtime_owned_released(true, 0, false)]
    #[tokio::test]
    async fn eni_wait_is_wall_clock_bound_and_continues_after_the_wait(
        #[case] owns_network: bool,
        #[case] elapsed_seconds: i64,
        #[case] interfaces_remain: bool,
    ) {
        let mut ec2 = MockEc2Api::new();
        ec2.expect_describe_network_interfaces().times(1)
            .withf(|request| request.filters.as_ref().unwrap()[0].values
                == ["AWS Lambda VPC ENI-test-basic-func*"])
            .returning(move |_| Ok(serde_json::from_value(serde_json::json!({
                "networkInterfaceSet": { "item": if interfaces_remain {
                    vec![serde_json::json!({"networkInterfaceId": "eni-shared", "description": "AWS Lambda VPC ENI-test-basic-func", "status": "available"})]
                } else { vec![] } }
            })).unwrap()));
        let ec2 = Arc::new(ec2);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_ec2_client()
            .returning(move |_| Ok(ec2.clone()));
        let started = chrono::Utc::now() - chrono::Duration::seconds(elapsed_seconds);
        let controller = AwsWorkerController {
            state: AwsWorkerState::WaitingForVpcEnisReleased,
            vpc_eni_wait_started_at: Some(started),
            ..Default::default()
        };
        // Persist and reload the deadline just as a later reconcile does.
        let controller: AwsWorkerController =
            serde_json::from_value(serde_json::to_value(controller).unwrap()).unwrap();
        let settings = if owns_network {
            StackSettings {
                network: Some(NetworkSettings::Create {
                    cidr: None,
                    availability_zones: 2,
                }),
                ..Default::default()
            }
        } else {
            existing_vpc_settings()
        };
        let mut executor = SingleControllerExecutor::builder()
            .resource(basic_function())
            .controller(controller)
            .platform(Platform::Aws)
            .dependency_lifecycle("default-network", ResourceLifecycle::Live)
            .with_dependency(
                Network::new("default-network".into())
                    .settings(settings.network.clone().unwrap())
                    .build(),
                AwsNetworkController::mock_ready("vpc-test", 2),
            )
            .stack_settings(settings)
            .service_provider(Arc::new(provider))
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        executor.step().await.unwrap();
        let controller = executor.internal_state::<AwsWorkerController>().unwrap();
        // Every network, runtime-owned or not, continues after the wait so the certificate and
        // log group are still deleted.
        let waiting = interfaces_remain && elapsed_seconds < 2700;
        assert_eq!(
            controller.state,
            if waiting {
                AwsWorkerState::WaitingForVpcEnisReleased
            } else {
                AwsWorkerState::DeletingCertificate
            }
        );
        assert_eq!(
            controller.vpc_eni_wait_started_at,
            if waiting { Some(started) } else { None }
        );
    }

    /// Past the wait, the worker deletion goes on to the certificate and log group steps for a
    /// runtime-owned network (`Live`) and for a setup-owned one (`Frozen`, deleted later by the
    /// setup stack): a lingering interface must not skip them.
    #[rstest]
    #[case::runtime_owned(ResourceLifecycle::Live)]
    #[case::setup_owned(ResourceLifecycle::Frozen)]
    #[tokio::test]
    async fn eni_wait_past_the_deadline_continues_to_the_remaining_delete_steps(
        #[case] network_lifecycle: ResourceLifecycle,
    ) {
        let mut ec2 = MockEc2Api::new();
        ec2.expect_describe_network_interfaces().returning(|_| {
            Ok(serde_json::from_value(serde_json::json!({
                "networkInterfaceSet": { "item": [{"networkInterfaceId": "eni-held", "description": "AWS Lambda VPC ENI-test-basic-func", "status": "available"}] }
            }))
            .unwrap())
        });
        let ec2 = Arc::new(ec2);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_ec2_client()
            .returning(move |_| Ok(ec2.clone()));
        let controller = AwsWorkerController {
            state: AwsWorkerState::WaitingForVpcEnisReleased,
            vpc_eni_wait_started_at: Some(
                chrono::Utc::now() - chrono::Duration::seconds(VPC_ENI_WAIT_SECONDS),
            ),
            ..Default::default()
        };
        let settings = StackSettings {
            network: Some(NetworkSettings::Create {
                cidr: None,
                availability_zones: 2,
            }),
            ..Default::default()
        };
        let mut executor = SingleControllerExecutor::builder()
            .resource(basic_function())
            .controller(controller)
            .platform(Platform::Aws)
            .dependency_lifecycle("default-network", network_lifecycle)
            .with_dependency(
                Network::new("default-network".into())
                    .settings(settings.network.clone().unwrap())
                    .build(),
                AwsNetworkController::mock_ready("vpc-test", 2),
            )
            .stack_settings(settings)
            .service_provider(Arc::new(provider))
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        executor.step().await.unwrap();
        let controller = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(controller.state, AwsWorkerState::DeletingCertificate);
        assert_eq!(controller.vpc_eni_wait_started_at, None);
    }

    #[rstest]
    #[case::interfaces_released(false)]
    #[case::shared_interfaces_outlive_deadline(true)]
    #[tokio::test]
    async fn existing_vpc_wait_keeps_execution_role_permissions_until_wait_finishes(
        #[case] reaches_deadline: bool,
    ) {
        let server = MockServer::start_async().await;
        let eni_response = |interface_type: &str, status: &str| {
            format!(
                "<DescribeNetworkInterfacesResponse><networkInterfaceSet><item>\
             <networkInterfaceId>eni-test</networkInterfaceId>\
             <description>AWS Lambda VPC ENI-test-basic-func</description>\
             <interfaceType>{interface_type}</interfaceType><status>{status}</status>\
             <vpcId>vpc-test</vpcId></item></networkInterfaceSet>\
             </DescribeNetworkInterfacesResponse>"
            )
        };
        let attached = server
            .mock_async(|when, then| {
                when.method(POST)
                    .body_contains("Action=DescribeNetworkInterfaces");
                then.status(200).body(eni_response("lambda", "in-use"));
            })
            .await;
        let mut aws_config = AwsClientConfig::mock();
        aws_config.service_overrides = Some(AwsServiceOverrides {
            endpoints: HashMap::from([("ec2".to_string(), server.base_url())]),
        });
        let ec2 = Ec2Client::new(
            reqwest::Client::new(),
            AwsCredentialProvider::from_config_sync(aws_config),
        );
        let iam_calls = Arc::new(AtomicUsize::new(0));
        let mut iam = MockIamApi::new();
        let calls = iam_calls.clone();
        iam.expect_list_attached_role_policies()
            .times(1)
            .returning(move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(serde_json::from_value(
                    serde_json::json!({"ListAttachedRolePoliciesResult": {}}),
                )
                .unwrap())
            });
        iam.expect_list_role_policies().times(1).returning(|_| {
            Ok(
                serde_json::from_value(serde_json::json!({"ListRolePoliciesResult": {
                    "PolicyNames": {"member": ["vpc-access"]}
                }}))
                .unwrap(),
            )
        });
        iam.expect_delete_role_policy()
            .times(1)
            .withf(|_, policy| policy == "vpc-access")
            .returning(|_, _| Ok(()));
        iam.expect_delete_role().times(1).returning(|_| Ok(()));
        let mut logs = MockCloudWatchLogsApi::new();
        logs.expect_delete_log_group().returning(|_| Ok(()));
        let ec2 = Arc::new(ec2);
        let iam = Arc::new(iam);
        let logs = Arc::new(logs);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_ec2_client()
            .returning(move |_| Ok(ec2.clone()));
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        provider
            .expect_get_aws_logs_client()
            .returning(move |_| Ok(logs.clone()));
        let worker = basic_function();
        let mut state = StackState::new(Platform::Aws);
        state.resource_prefix = "test".into();
        add_recorded_test_network(&mut state);
        state.resources.insert(
            worker.id.clone(),
            StackResourceState::builder()
                .resource_type(Worker::RESOURCE_TYPE.to_string())
                .status(ResourceStatus::Deleting)
                .config(Resource::new(worker))
                .lifecycle(ResourceLifecycle::Live)
                .dependencies(vec![
                    alien_core::ResourceRef::new(
                        ServiceAccount::RESOURCE_TYPE,
                        "default-profile-sa",
                    ),
                    alien_core::ResourceRef::new(Network::RESOURCE_TYPE, "default-network"),
                ])
                .internal_state(
                    serialize_controller(&AwsWorkerController {
                        state: AwsWorkerState::WaitingForVpcEnisReleased,
                        ..Default::default()
                    })
                    .unwrap(),
                )
                .build(),
        );
        state
            .resources
            .get_mut("basic-func")
            .unwrap()
            .internal_state
            .as_mut()
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("vpcEniWaitStartedAt");
        let mut role_controller =
            AwsServiceAccountController::mock_ready("test-default-profile-sa");
        role_controller.transition_to_delete_start().unwrap();
        state.resources.insert(
            "default-profile-sa".into(),
            StackResourceState::builder()
                .resource_type(ServiceAccount::RESOURCE_TYPE.to_string())
                .status(ResourceStatus::Deleting)
                .config(Resource::new(
                    ServiceAccount::new("default-profile-sa".into()).build(),
                ))
                .lifecycle(ResourceLifecycle::Frozen)
                .dependencies(vec![alien_core::ResourceRef::new(
                    Network::RESOURCE_TYPE,
                    "default-network",
                )])
                .internal_state(serialize_controller(&role_controller).unwrap())
                .build(),
        );
        let config = DeploymentConfig::builder()
            .stack_settings(existing_vpc_settings())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();
        let executor = StackExecutor::for_deletion_with_service_provider(
            ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
            &config,
            Arc::new(provider),
            None,
        )
        .unwrap();
        state = executor.step(state).await.unwrap().next_state;
        attached.assert_hits_async(1).await;
        attached.delete_async().await;
        assert_eq!(iam_calls.load(Ordering::SeqCst), 0);

        // AWS changes a detached Lambda ENI to interface/available before deleting it.
        // Model EC2's type filtering: a lambda-only query incorrectly sees no interfaces.
        let detached = server
            .mock_async(|when, then| {
                when.method(POST)
                    .body_contains("Action=DescribeNetworkInterfaces")
                    .body_contains("Filter.2.Name=interface-type")
                    .body_contains("Filter.2.Value.2=interface");
                then.status(200)
                    .body(eni_response("interface", "available"));
            })
            .await;
        let absent = server
            .mock_async(|when, then| {
                when.method(POST)
                    .body_contains("Action=DescribeNetworkInterfaces");
                then.status(200).body(
                    "<DescribeNetworkInterfacesResponse><networkInterfaceSet/>\
                 </DescribeNetworkInterfacesResponse>",
                );
            })
            .await;
        // More than the old 90-poll limit, without advancing wall time. A scheduler
        // that reconciles quickly must neither fail deletion nor remove permissions.
        for _ in 0..125 {
            state = executor.step(state).await.unwrap().next_state;
            state = serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
            assert_eq!(
                state.resources["basic-func"].status,
                ResourceStatus::Deleting
            );
            assert_eq!(iam_calls.load(Ordering::SeqCst), 0);
        }
        detached.assert_hits_async(125).await;
        absent.assert_hits_async(0).await;
        if reaches_deadline {
            let resource = state.resources.get_mut("basic-func").unwrap();
            let mut controller: AwsWorkerController =
                serde_json::from_value(resource.internal_state.clone().unwrap()).unwrap();
            controller.vpc_eni_wait_started_at =
                Some(chrono::Utc::now() - chrono::Duration::seconds(45 * 60));
            resource.internal_state = Some(serialize_controller(&controller).unwrap());
        } else {
            detached.delete_async().await;
        }
        for _ in 0..20 {
            state = executor.step(state).await.unwrap().next_state;
            if state.resources["default-profile-sa"].status == ResourceStatus::Deleted {
                break;
            }
        }
        assert_eq!(
            state.resources["basic-func"].status,
            ResourceStatus::Deleted
        );
        assert_eq!(
            state.resources["default-profile-sa"].status,
            ResourceStatus::Deleted
        );
        assert_eq!(iam_calls.load(Ordering::SeqCst), 1);
    }

    // ─────────────── DELETE WITH TAG-CONDITIONED READS ────────────────

    const TEST_CERTIFICATE_ARN: &str =
        "arn:aws:acm:us-east-1:123456789012:certificate/test-cert-id";

    fn access_denied() -> AlienError<CloudClientErrorData> {
        AlienError::new(CloudClientErrorData::RemoteAccessDenied {
            resource_type: "Worker".to_string(),
            resource_name: "test-public-func".to_string(),
            message: "permission denied".to_string(),
        })
    }

    /// Lambda's answer to the concurrency read of a function that is gone, which is granted on
    /// functions without the stack's tag.
    fn function_gone() -> AlienError<CloudClientErrorData> {
        AlienError::new(CloudClientErrorData::RemoteResourceNotFound {
            resource_type: "Worker".to_string(),
            resource_name: "test-public-func".to_string(),
        })
    }

    /// Deletes a running public worker with the stack executor that production uses, in a
    /// stack that owns its VPC. The VPC detach is always denied, as it is for a function
    /// without the stack's tags. Returns the worker's final state.
    ///
    /// The stack executor matters here: it decides what a denied call does to the rest of the
    /// delete flow.
    #[bon::builder]
    async fn delete_public_worker_in_created_vpc(
        mut mock_lambda: MockLambdaApi,
        mock_ec2: MockEc2Api,
        mock_acm: MockAcmApi,
        #[builder(default = MockCloudWatchLogsApi::new())] mock_logs: MockCloudWatchLogsApi,
        #[builder(default)] uses_custom_domain: bool,
    ) -> StackResourceState {
        let worker = function_public_ingress();
        let worker_id = worker.id.clone();
        let mut controller = AwsWorkerController::mock_ready(&format!("test-{worker_id}"));
        controller.certificate_arn = Some(TEST_CERTIFICATE_ARN.to_string());
        controller.uses_custom_domain = uses_custom_domain;

        let mut state = StackState::new(Platform::Aws);
        state.resource_prefix = "test".to_string();
        add_recorded_test_network(&mut state);
        state.resources.insert(
            worker_id.clone(),
            StackResourceState::builder()
                .resource_type(Worker::RESOURCE_TYPE.to_string())
                .status(ResourceStatus::Running)
                .config(Resource::new(worker))
                .internal_state(serialize_controller(&controller).unwrap())
                .lifecycle(ResourceLifecycle::Live)
                .dependencies(vec![alien_core::ResourceRef::new(
                    Network::RESOURCE_TYPE,
                    "default-network",
                )])
                .build(),
        );

        mock_lambda
            .expect_update_function_configuration()
            .returning(|_, _| Err(access_denied()));
        let mock_lambda = Arc::new(mock_lambda);
        let mock_ec2 = Arc::new(mock_ec2);
        let mock_acm = Arc::new(mock_acm);
        let mock_logs = Arc::new(mock_logs);
        let mut mock_provider = MockPlatformServiceProvider::new();
        mock_provider
            .expect_get_aws_lambda_client()
            .returning(move |_| Ok(mock_lambda.clone()));
        mock_provider
            .expect_get_aws_ec2_client()
            .returning(move |_| Ok(mock_ec2.clone()));
        mock_provider
            .expect_get_aws_acm_client()
            .returning(move |_| Ok(mock_acm.clone()));
        mock_provider
            .expect_get_aws_logs_client()
            .returning(move |_| Ok(mock_logs.clone()));

        let deployment_config = DeploymentConfig::builder()
            .stack_settings(StackSettings {
                network: Some(NetworkSettings::Create {
                    cidr: None,
                    availability_zones: 2,
                }),
                ..Default::default()
            })
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();
        let executor = StackExecutor::for_deletion_with_service_provider(
            ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
            &deployment_config,
            Arc::new(mock_provider),
            None,
        )
        .unwrap();

        // Step without sleeping, as an external orchestrator would; the cap only stops a
        // regression from looping forever.
        for _ in 0..30 {
            state = executor.step(state).await.unwrap().next_state;
            let worker = &state.resources[&worker_id];
            if worker.status != ResourceStatus::Running && worker.status != ResourceStatus::Deleting
            {
                return worker.clone();
            }
        }
        panic!("worker delete did not finish within 30 steps");
    }

    /// A function deleted out of band has no tags, so the tag-scoped detach and delete are
    /// denied. The read granted on functions without the stack's tag answers NotFound, so the
    /// function is gone, and the delete still waits for the Lambda network interfaces and
    /// deletes only imported certificates.
    #[rstest]
    #[case::imported_certificate(false)]
    #[case::customer_certificate(true)]
    #[tokio::test]
    async fn test_delete_finishes_cleanup_when_the_function_was_deleted_out_of_band(
        #[case] uses_custom_domain: bool,
    ) {
        let calls = Arc::new(Mutex::new(Vec::new()));

        let mut mock_lambda = MockLambdaApi::new();
        let recorded = calls.clone();
        mock_lambda.expect_delete_function().returning(move |_, _| {
            recorded.lock().unwrap().push("DeleteFunction");
            Err(access_denied())
        });
        let recorded = calls.clone();
        mock_lambda
            .expect_get_function_concurrency()
            .returning(move |_| {
                recorded.lock().unwrap().push("GetFunctionConcurrency");
                Err(function_gone())
            });
        // Tag-scoped, so a gone function answers it AccessDenied.
        let recorded = calls.clone();
        mock_lambda
            .expect_get_function_configuration()
            .returning(move |_, _| {
                recorded.lock().unwrap().push("GetFunctionConfiguration");
                Err(access_denied())
            });

        let mut mock_ec2 = MockEc2Api::new();
        let recorded = calls.clone();
        mock_ec2
            .expect_describe_network_interfaces()
            .withf(|request| {
                request.filters.as_ref().is_some_and(|filters| {
                    filters.iter().any(|filter| {
                        filter.name == "description"
                            && filter.values == ["AWS Lambda VPC ENI-test-public-func*"]
                    })
                })
            })
            .returning(move |_| {
                recorded.lock().unwrap().push("DescribeNetworkInterfaces");
                Ok(DescribeNetworkInterfacesResponse {
                    network_interface_set: None,
                    next_token: None,
                })
            });

        let mut mock_acm = MockAcmApi::new();
        let recorded = calls.clone();
        mock_acm
            .expect_delete_certificate()
            .times(if uses_custom_domain { 0 } else { 1 })
            .withf(|certificate_arn| certificate_arn == TEST_CERTIFICATE_ARN)
            .returning(move |_| {
                recorded.lock().unwrap().push("DeleteCertificate");
                Ok(())
            });

        let mut mock_logs = MockCloudWatchLogsApi::new();
        let recorded = calls.clone();
        mock_logs
            .expect_delete_log_group()
            .withf(|name| name == "/aws/lambda/test-public-func")
            .times(1)
            .returning(move |_| {
                recorded.lock().unwrap().push("DeleteLogGroup");
                Ok(())
            });

        let worker = delete_public_worker_in_created_vpc()
            .mock_lambda(mock_lambda)
            .mock_ec2(mock_ec2)
            .mock_acm(mock_acm)
            .mock_logs(mock_logs)
            .uses_custom_domain(uses_custom_domain)
            .call()
            .await;

        // Detach probe, delete and its probe, then the wait for the function to be gone.
        let mut expected_calls = vec![
            "GetFunctionConcurrency",
            "DeleteFunction",
            "GetFunctionConcurrency",
            "GetFunctionConfiguration",
            "DescribeNetworkInterfaces",
        ];
        if !uses_custom_domain {
            expected_calls.push("DeleteCertificate");
        }
        expected_calls.push("DeleteLogGroup");
        assert_eq!(*calls.lock().unwrap(), expected_calls);
        assert_eq!(worker.status, ResourceStatus::Deleted);
    }

    /// A role that has lost its permissions cannot confirm the Lambda network interfaces are
    /// released. The delete stops there as `DeleteFailed` instead of reporting `Deleted`.
    #[tokio::test]
    async fn test_delete_fails_when_calls_after_the_function_delete_are_denied() {
        let calls = Arc::new(Mutex::new(Vec::new()));

        let mut mock_lambda = MockLambdaApi::new();
        let recorded = calls.clone();
        mock_lambda.expect_delete_function().returning(move |_, _| {
            recorded.lock().unwrap().push("DeleteFunction");
            Err(access_denied())
        });
        let recorded = calls.clone();
        mock_lambda
            .expect_get_function_concurrency()
            .returning(move |_| {
                recorded.lock().unwrap().push("GetFunctionConcurrency");
                Err(function_gone())
            });
        // Tag-scoped, so a gone function answers it AccessDenied.
        let recorded = calls.clone();
        mock_lambda
            .expect_get_function_configuration()
            .returning(move |_, _| {
                recorded.lock().unwrap().push("GetFunctionConfiguration");
                Err(access_denied())
            });

        let mut mock_ec2 = MockEc2Api::new();
        let recorded = calls.clone();
        mock_ec2
            .expect_describe_network_interfaces()
            .returning(move |_| {
                recorded.lock().unwrap().push("DescribeNetworkInterfaces");
                Err(access_denied())
            });

        let worker = delete_public_worker_in_created_vpc()
            .mock_lambda(mock_lambda)
            .mock_ec2(mock_ec2)
            .mock_acm(MockAcmApi::new())
            .call()
            .await;

        // The denial may be transient, so the describe is retried before the delete fails.
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls[..4],
            [
                "GetFunctionConcurrency",
                "DeleteFunction",
                "GetFunctionConcurrency",
                "GetFunctionConfiguration"
            ]
        );
        assert!(calls.len() > 5, "{calls:?}");
        assert!(
            calls[4..]
                .iter()
                .all(|call| *call == "DescribeNetworkInterfaces"),
            "{calls:?}"
        );
        assert_eq!(worker.status, ResourceStatus::DeleteFailed);
    }

    /// Whether the codes of `error` and its sources include `code`.
    fn error_chain_has_code(error: &AlienError, code: &str) -> bool {
        let mut current = Some(error);
        while let Some(error) = current {
            if error.code == code {
                return true;
            }
            current = error.source.as_deref();
        }
        false
    }

    /// The function still exists: the tag-scoped detach is denied but the concurrency read
    /// succeeds, so the denial is real. The delete ends `DeleteFailed` with the denial, without
    /// deleting anything, and the worker keeps its ARN.
    #[tokio::test]
    async fn test_delete_of_a_function_that_still_exists_behind_a_denial_fails() {
        let mut mock_lambda = MockLambdaApi::new();
        mock_lambda.expect_delete_function().times(0);
        mock_lambda
            .expect_get_function_concurrency()
            .times(1)
            .returning(|_| {
                Ok(FunctionConcurrency {
                    reserved_concurrent_executions: None,
                })
            });

        let worker = delete_public_worker_in_created_vpc()
            .mock_lambda(mock_lambda)
            .mock_ec2(MockEc2Api::new())
            .mock_acm(MockAcmApi::new())
            .call()
            .await;

        assert_eq!(worker.status, ResourceStatus::DeleteFailed);
        let error = worker.error.as_ref().expect("the denial is recorded");
        assert!(
            error_chain_has_code(error, "REMOTE_ACCESS_DENIED"),
            "{error:?}"
        );
        let kept = worker
            .internal_state
            .as_ref()
            .expect("state is kept")
            .to_string();
        assert!(
            kept.contains("arn:aws:lambda:us-east-1:123456789012:function:test-public-func"),
            "the worker keeps its ARN: {kept}"
        );
    }

    /// A role set up before the read was granted on functions without the stack's tag: the
    /// read of a gone function is denied like the detach. Nothing confirms the function is
    /// gone, so the delete ends `DeleteFailed` with the denial instead of `Deleted`.
    #[tokio::test]
    async fn test_delete_without_the_tag_absent_read_reports_the_denial() {
        let mut mock_lambda = MockLambdaApi::new();
        mock_lambda.expect_delete_function().times(0);
        mock_lambda
            .expect_get_function_concurrency()
            .returning(|_| Err(access_denied()));

        let worker = delete_public_worker_in_created_vpc()
            .mock_lambda(mock_lambda)
            .mock_ec2(MockEc2Api::new())
            .mock_acm(MockAcmApi::new())
            .call()
            .await;

        assert_eq!(worker.status, ResourceStatus::DeleteFailed);
        let error = worker.error.as_ref().expect("the denial is recorded");
        assert!(
            error_chain_has_code(error, "REMOTE_ACCESS_DENIED"),
            "{error:?}"
        );
        assert!(
            worker.internal_state.is_some(),
            "the controller state is kept"
        );
    }

    // ─────────────── SPECIFIC VALIDATION TESTS ─────────────────

    /// Test that verifies public workers go through ACM certificate import and API Gateway setup.
    #[tokio::test]
    async fn test_public_function_creates_api_gateway_and_certificate() {
        let worker = function_public_ingress();
        let worker_name = format!("test-{}", worker.id);
        let domain_metadata = create_test_domain_metadata(&worker.id);

        let mut mock_lambda = MockLambdaApi::new();

        // Mock worker creation
        let worker_name_for_create = worker_name.clone();
        mock_lambda
            .expect_create_function()
            .returning(move |_| Ok(create_successful_function_response(&worker_name_for_create)));

        let worker_name_for_get = worker_name.clone();
        mock_lambda
            .expect_get_function_configuration()
            .returning(move |_, _| Ok(create_successful_function_response(&worker_name_for_get)))
            .times(1);

        // Validate API Gateway permission is added with the correct apigateway principal
        mock_lambda
            .expect_add_permission()
            .withf(|_, request| {
                request.statement_id == "ApiGatewayInvoke"
                    && request.action == "lambda:InvokeFunction"
                    && request.principal == "apigateway.amazonaws.com"
            })
            .returning(|_, _| Ok(AddPermissionResponse { statement: None }));

        // Mock self-binding env var update
        let worker_name_for_config_update = worker_name.clone();
        mock_lambda
            .expect_get_function_environment()
            .returning(|_| Ok(HashMap::new()));
        mock_lambda
            .expect_update_function_configuration()
            .returning(move |_, _| {
                Ok(create_successful_function_response(
                    &worker_name_for_config_update,
                ))
            });

        mock_lambda
            .expect_delete_function()
            .returning(|_, _| Ok(()));
        mock_lambda
            .expect_get_function_configuration()
            .returning(|_, _| {
                Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceNotFound {
                        resource_type: "Worker".to_string(),
                        resource_name: "test-worker".to_string(),
                    },
                ))
            });

        // Validate ACM certificate import
        let mut mock_acm = MockAcmApi::new();
        mock_acm
            .expect_list_certificates()
            .returning(|_| Ok(ListCertificatesResponse::default()));
        mock_acm
            .expect_import_certificate()
            .times(1)
            .returning(|_| {
                Ok(ImportCertificateResponse {
                    certificate_arn: "arn:aws:acm:us-east-1:123456789012:certificate/test-cert-id"
                        .to_string(),
                })
            });
        mock_acm.expect_delete_certificate().returning(|_| Ok(()));

        // Validate API Gateway is created with the worker's name in the API name
        let mut mock_apigw = MockApiGatewayV2Api::new();
        mock_apigw
            .expect_create_api()
            .withf(|request| request.name.contains("public-func"))
            .returning(|_| {
                Ok(Api {
                    api_id: Some("test-api-id".to_string()),
                    api_endpoint: None,
                    name: None,
                    protocol_type: None,
                })
            });
        mock_apigw.expect_create_integration().returning(|_, _| {
            Ok(Integration {
                integration_id: Some("test-integration-id".to_string()),
                integration_type: None,
                integration_uri: None,
            })
        });
        mock_apigw.expect_create_route().returning(|_, _| {
            Ok(Route {
                route_id: Some("test-route-id".to_string()),
                route_key: None,
            })
        });
        mock_apigw.expect_create_stage().returning(|_, _| {
            Ok(Stage {
                stage_name: Some("$default".to_string()),
                auto_deploy: None,
            })
        });
        mock_apigw.expect_create_domain_name().returning(|_| {
            Ok(DomainName {
                domain_name: Some("public-func.test.example.com".to_string()),
                domain_name_configurations: Some(vec![DomainNameConfiguration {
                    certificate_arn: "arn:aws:acm:us-east-1:123456789012:certificate/test-cert-id"
                        .to_string(),
                    endpoint_type: "REGIONAL".to_string(),
                    security_policy: "TLS_1_2".to_string(),
                    api_gateway_domain_name: Some(
                        "test.execute-api.us-east-1.amazonaws.com".to_string(),
                    ),
                    hosted_zone_id: Some("Z1D633PJN98FT9".to_string()),
                }]),
                tags: None,
            })
        });
        mock_apigw.expect_create_api_mapping().returning(|_, _| {
            Ok(ApiMapping {
                api_mapping_id: Some("test-mapping-id".to_string()),
                api_mapping_key: None,
                stage: None,
            })
        });
        mock_apigw
            .expect_delete_api_mapping()
            .returning(|_, _| Ok(()));
        mock_apigw.expect_delete_domain_name().returning(|_| Ok(()));
        mock_apigw.expect_delete_api().returning(|_| Ok(()));

        let mock_provider = setup_mock_service_provider(
            Arc::new(mock_lambda),
            Some(Arc::new(mock_acm)),
            Some(Arc::new(mock_apigw)),
        );

        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(mock_provider)
            .domain_metadata(domain_metadata)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();

        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Running);

        // Verify URL is in outputs (derived from domain_metadata FQDN)
        let outputs = executor.outputs().unwrap();
        let function_outputs = outputs.downcast_ref::<WorkerOutputs>().unwrap();
        assert!(function_outputs.public_endpoints.contains_key("default"));
    }

    /// Test that verifies private workers don't get URL creation
    #[tokio::test]
    async fn test_private_function_skips_url_creation() {
        let worker = function_private_ingress();
        let worker_name = format!("test-{}", worker.id);

        let mut mock_lambda = MockLambdaApi::new();

        // Mock worker creation
        let worker_name_for_create = worker_name.clone();
        mock_lambda
            .expect_create_function()
            .returning(move |_| Ok(create_successful_function_response(&worker_name_for_create)));

        let worker_name_for_get = worker_name.clone();
        mock_lambda
            .expect_get_function_configuration()
            .returning(move |_, _| Ok(create_successful_function_response(&worker_name_for_get)))
            .times(1);

        // API Gateway and permission should NOT be called for private workers
        mock_lambda.expect_add_permission().times(0);

        mock_lambda
            .expect_delete_function()
            .returning(|_, _| Ok(()));
        mock_lambda
            .expect_get_function_configuration()
            .returning(|_, _| {
                Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceNotFound {
                        resource_type: "Worker".to_string(),
                        resource_name: "test-worker".to_string(),
                    },
                ))
            });

        let mock_provider = setup_mock_service_provider(Arc::new(mock_lambda), None, None);

        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(mock_provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();

        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Running);

        // Verify no URL in outputs
        let outputs = executor.outputs().unwrap();
        let function_outputs = outputs.downcast_ref::<WorkerOutputs>().unwrap();
        assert!(function_outputs.public_endpoints.is_empty());
    }

    /// Lambda mock for a private worker's create flow that records when the
    /// function is created.
    fn lambda_mock_recording_create(
        worker_name: &str,
        calls: Arc<Mutex<Vec<String>>>,
    ) -> MockLambdaApi {
        let mut mock_lambda = MockLambdaApi::new();
        let worker_name_for_create = worker_name.to_string();
        mock_lambda.expect_create_function().returning(move |_| {
            calls.lock().unwrap().push("CreateFunction".to_string());
            Ok(create_successful_function_response(&worker_name_for_create))
        });
        let worker_name_for_get = worker_name.to_string();
        mock_lambda
            .expect_get_function_configuration()
            .returning(move |_, _| Ok(create_successful_function_response(&worker_name_for_get)));
        mock_lambda
    }

    #[tokio::test]
    async fn test_create_makes_the_log_group_with_retention_before_the_function() {
        let worker = function_private_ingress();
        let worker_name = format!("test-{}", worker.id);
        let calls = Arc::new(Mutex::new(Vec::new()));

        let mut mock_logs = MockCloudWatchLogsApi::new();
        let create_calls = calls.clone();
        mock_logs
            .expect_create_log_group()
            .times(1)
            .returning(move |request| {
                assert!(request.tags.is_none());
                create_calls
                    .lock()
                    .unwrap()
                    .push(format!("CreateLogGroup {}", request.log_group_name));
                Ok(())
            });
        let retention_calls = calls.clone();
        mock_logs
            .expect_put_retention_policy()
            .times(1)
            .returning(move |request| {
                retention_calls.lock().unwrap().push(format!(
                    "PutRetentionPolicy {} {}",
                    request.log_group_name, request.retention_in_days
                ));
                Ok(())
            });
        let mock_provider = setup_mock_service_provider_with_logs(
            Arc::new(lambda_mock_recording_create(&worker_name, calls.clone())),
            None,
            None,
            Arc::new(mock_logs),
        );

        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(mock_provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        executor.run_until_terminal().await.unwrap();

        assert_eq!(executor.status(), ResourceStatus::Running);
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                format!("CreateLogGroup /aws/lambda/{worker_name}"),
                format!("PutRetentionPolicy /aws/lambda/{worker_name} 365"),
                "CreateFunction".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn test_create_sets_retention_on_an_existing_log_group() {
        let worker = function_private_ingress();
        let worker_name = format!("test-{}", worker.id);
        let calls = Arc::new(Mutex::new(Vec::new()));

        let mut mock_logs = MockCloudWatchLogsApi::new();
        mock_logs
            .expect_create_log_group()
            .times(1)
            .returning(|request| {
                Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceConflict {
                        resource_type: "CloudWatch Logs log group".to_string(),
                        resource_name: request.log_group_name,
                        message: "The specified log group already exists".to_string(),
                    },
                ))
            });
        let retention_calls = calls.clone();
        mock_logs
            .expect_put_retention_policy()
            .times(1)
            .returning(move |request| {
                retention_calls
                    .lock()
                    .unwrap()
                    .push(format!("PutRetentionPolicy {}", request.retention_in_days));
                Ok(())
            });
        let mock_provider = setup_mock_service_provider_with_logs(
            Arc::new(lambda_mock_recording_create(&worker_name, calls.clone())),
            None,
            None,
            Arc::new(mock_logs),
        );

        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(mock_provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        executor.run_until_terminal().await.unwrap();

        assert_eq!(executor.status(), ResourceStatus::Running);
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                "PutRetentionPolicy 365".to_string(),
                "CreateFunction".to_string()
            ]
        );
    }

    /// Mock CloudWatch Logs whose create and retention calls answer with the
    /// given results, recording each call.
    fn logs_mock_answering(
        calls: Arc<Mutex<Vec<String>>>,
        create: fn(String) -> alien_client_core::Result<()>,
        retention: fn(String) -> alien_client_core::Result<()>,
    ) -> MockCloudWatchLogsApi {
        let mut mock_logs = MockCloudWatchLogsApi::new();
        let create_calls = calls.clone();
        mock_logs
            .expect_create_log_group()
            .returning(move |request| {
                create_calls
                    .lock()
                    .unwrap()
                    .push("CreateLogGroup".to_string());
                create(request.log_group_name)
            });
        mock_logs
            .expect_put_retention_policy()
            .returning(move |request| {
                calls.lock().unwrap().push("PutRetentionPolicy".to_string());
                retention(request.log_group_name)
            });
        mock_logs
    }

    /// CreateLogGroup denied, as the real client reports AWS's answer.
    fn create_log_group_denied(log_group_name: String) -> alien_client_core::Result<()> {
        Err(logs_access_denied::error("CreateLogGroup", &log_group_name))
    }

    /// PutRetentionPolicy denied, as the real client reports AWS's answer.
    fn retention_denied(log_group_name: String) -> alien_client_core::Result<()> {
        Err(logs_access_denied::error(
            "PutRetentionPolicy",
            &log_group_name,
        ))
    }

    fn throttled(_: String) -> alien_client_core::Result<()> {
        Err(AlienError::new(CloudClientErrorData::RateLimitExceeded {
            message: "Rate exceeded".to_string(),
        }))
    }

    async fn run_private_worker_create(
        logs: MockCloudWatchLogsApi,
        calls: Arc<Mutex<Vec<String>>>,
    ) -> (ResourceStatus, crate::error::Result<()>) {
        let worker = function_private_ingress();
        let worker_name = format!("test-{}", worker.id);
        let mock_provider = setup_mock_service_provider_with_logs(
            Arc::new(lambda_mock_recording_create(&worker_name, calls)),
            None,
            None,
            Arc::new(logs),
        );
        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(mock_provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        let result = executor.run_until_terminal().await;
        (executor.status(), result)
    }

    /// A setup from before the log permissions existed leaves the management
    /// role without them; the worker must still be created.
    #[rstest]
    #[case::create_denied(create_log_group_denied as fn(String) -> alien_client_core::Result<()>, &["CreateLogGroup", "CreateFunction"][..])]
    #[case::retention_denied(|_: String| Ok(()), &["CreateLogGroup", "PutRetentionPolicy", "CreateFunction"][..])]
    #[tokio::test]
    async fn test_create_continues_when_log_group_access_is_denied(
        #[case] create: fn(String) -> alien_client_core::Result<()>,
        #[case] expected_calls: &[&str],
    ) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let logs = logs_mock_answering(calls.clone(), create, retention_denied);

        let (status, result) = run_private_worker_create(logs, calls.clone()).await;

        result.expect("access denied on the log group does not fail the worker");
        assert_eq!(status, ResourceStatus::Running);
        assert_eq!(*calls.lock().unwrap(), expected_calls);
    }

    #[tokio::test]
    async fn test_create_fails_on_other_log_group_errors() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let logs = logs_mock_answering(calls.clone(), throttled, |_| Ok(()));

        let (_, result) = run_private_worker_create(logs, calls.clone()).await;

        let error = result.expect_err("a throttled log group create fails the worker");
        assert_eq!(error.code, "CLOUD_PLATFORM_ERROR");
        assert_eq!(*calls.lock().unwrap(), vec!["CreateLogGroup".to_string()]);
    }

    #[tokio::test]
    async fn test_function_creation_allows_slow_aws_activation() {
        let worker = function_private_ingress();
        let worker_name = format!("test-{}", worker.id);
        let status_checks = Arc::new(AtomicUsize::new(0));

        let mut mock_lambda = MockLambdaApi::new();
        let worker_name_for_create = worker_name.clone();
        mock_lambda
            .expect_create_function()
            .returning(move |_| Ok(create_successful_function_response(&worker_name_for_create)));

        let worker_name_for_get = worker_name.clone();
        let status_checks_for_mock = Arc::clone(&status_checks);
        mock_lambda
            .expect_get_function_configuration()
            .times(22)
            .returning(move |_, _| {
                if status_checks_for_mock.fetch_add(1, Ordering::SeqCst) < 21 {
                    return Ok(FunctionConfiguration {
                        function_name: Some(worker_name_for_get.clone()),
                        function_arn: Some(format!(
                            "arn:aws:lambda:us-east-1:123456789012:function:{}",
                            worker_name_for_get
                        )),
                        state: Some("Pending".to_string()),
                        last_update_status: Some("InProgress".to_string()),
                        ..Default::default()
                    });
                }

                Ok(create_successful_function_response(&worker_name_for_get))
            });

        let mock_provider = setup_mock_service_provider(Arc::new(mock_lambda), None, None);
        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(mock_provider)
            .with_test_dependencies()
            .build()
            .await
            .expect("executor should build");

        // Step directly so the test exercises the wait without sleeping for every production
        // polling delay.
        let mut wait_started_at = None;
        for _ in 0..30 {
            executor
                .step()
                .await
                .expect("slow AWS activation should remain within the polling window");
            let controller = executor.internal_state::<AwsWorkerController>().unwrap();
            if controller.state == AwsWorkerState::CreateWaitForActive
                && controller.wait_for_lambda_started_at.is_some()
            {
                // Every pending poll measures from the first one.
                let started = controller.wait_for_lambda_started_at;
                assert_eq!(*wait_started_at.get_or_insert(started), started);
            }
            if executor.status() == ResourceStatus::Running {
                break;
            }
        }

        assert_eq!(executor.status(), ResourceStatus::Running);
        assert_eq!(status_checks.load(Ordering::SeqCst), 22);
        assert!(
            wait_started_at.is_some(),
            "the pending polls record a wait start"
        );
        assert_eq!(
            executor
                .internal_state::<AwsWorkerController>()
                .unwrap()
                .wait_for_lambda_started_at,
            None,
            "the wait start is cleared once the function is active"
        );
    }

    /// A function read as Lambda reports it mid-create or mid-update.
    fn lambda_read(state: &str, last_update_status: &str) -> FunctionConfiguration {
        FunctionConfiguration {
            function_name: Some("test-basic-func".to_string()),
            function_arn: Some(
                "arn:aws:lambda:us-east-1:123456789012:function:test-basic-func".to_string(),
            ),
            state: Some(state.to_string()),
            last_update_status: Some(last_update_status.to_string()),
            ..Default::default()
        }
    }

    fn lambda_provider_reading(read: FunctionConfiguration) -> Arc<MockPlatformServiceProvider> {
        let mut lambda = MockLambdaApi::new();
        lambda
            .expect_get_function_configuration()
            .times(1)
            .returning(move |_, _| Ok(read.clone()));
        let lambda = Arc::new(lambda);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_lambda_client()
            .returning(move |_| Ok(lambda.clone()));
        Arc::new(provider)
    }

    /// A Lambda failure ends the wait on the first read with Lambda's reason, instead of
    /// polling a function that cannot recover until the wait times out.
    #[rstest]
    #[case::create_state_failed(
        AwsWorkerState::CreateWaitForActive,
        "Failed",
        "Failed",
        "Lambda function create of 'basic-func' failed: State=Failed (SubnetOutOfIPAddresses: All subnets are out of IP addresses.)"
    )]
    #[case::update_failed(
        AwsWorkerState::UpdateConfigWaitForActive,
        "Active",
        "Failed",
        "Lambda configuration update of 'basic-func' failed: LastUpdateStatus=Failed (EniLimitExceeded: The ENI limit was reached.)"
    )]
    #[tokio::test]
    async fn lambda_wait_fails_on_the_first_failed_read(
        #[case] wait_state: AwsWorkerState,
        #[case] state: &str,
        #[case] last_update_status: &str,
        #[case] expected_message: &str,
    ) {
        let mut read = lambda_read(state, last_update_status);
        if state == "Failed" {
            read.state_reason_code = Some("SubnetOutOfIPAddresses".to_string());
            read.state_reason = Some("All subnets are out of IP addresses.".to_string());
        } else {
            read.last_update_status_reason_code = Some("EniLimitExceeded".to_string());
            read.last_update_status_reason = Some("The ENI limit was reached.".to_string());
        }
        let controller = AwsWorkerController {
            state: wait_state.clone(),
            arn: read.function_arn.clone(),
            // A wait already under way: the failure must also clear its start, so a retry
            // after the cause is fixed gets a full window.
            wait_for_lambda_started_at: Some(chrono::Utc::now() - chrono::Duration::seconds(30)),
            ..Default::default()
        };
        let mut executor = SingleControllerExecutor::builder()
            .resource(basic_function())
            .controller(controller)
            .platform(Platform::Aws)
            .service_provider(lambda_provider_reading(read))
            .with_test_dependencies()
            .build()
            .await
            .unwrap();

        let error = executor
            .step()
            .await
            .expect_err("a failed function ends the wait");

        assert_eq!(error.code, "CLOUD_RESOURCE_FAILED");
        assert!(!error.retryable);
        assert_eq!(error.message, expected_message);
        let controller = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(controller.state, wait_state);
        assert_eq!(controller.wait_for_lambda_started_at, None);
    }

    /// A delete can cut into a create or update wait and keep its start. The VPC detach that
    /// follows must measure its own window, not time out at once on the inherited start.
    #[tokio::test]
    async fn vpc_detach_wait_does_not_inherit_an_interrupted_wait_start() {
        let settings = existing_vpc_settings();
        let mut lambda = MockLambdaApi::new();
        lambda
            .expect_update_function_configuration()
            .times(1)
            .returning(|_, _| Ok(lambda_read("Active", "InProgress")));
        lambda
            .expect_get_function_configuration()
            .times(1)
            .returning(|_, _| Ok(lambda_read("Active", "InProgress")));
        let lambda = Arc::new(lambda);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_lambda_client()
            .returning(move |_| Ok(lambda.clone()));
        let controller = AwsWorkerController {
            state: AwsWorkerState::DetachingVpcConfig,
            arn: lambda_read("Active", "Successful").function_arn,
            // Left by a create wait that the delete interrupted two hours ago.
            wait_for_lambda_started_at: Some(chrono::Utc::now() - chrono::Duration::hours(2)),
            ..Default::default()
        };
        let mut executor = SingleControllerExecutor::builder()
            .resource(basic_function())
            .controller(controller)
            .platform(Platform::Aws)
            .with_dependency(
                Network::new("default-network".into())
                    .settings(settings.network.clone().unwrap())
                    .build(),
                AwsNetworkController::mock_ready("vpc-test", 2),
            )
            .stack_settings(settings)
            .service_provider(Arc::new(provider))
            .with_test_dependencies()
            .build()
            .await
            .unwrap();

        executor.step().await.expect("the detach is requested");
        let controller = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(controller.state, AwsWorkerState::DetachVpcWaitForActive);
        assert_eq!(controller.wait_for_lambda_started_at, None);

        let step = executor
            .step()
            .await
            .expect("a detach in progress keeps waiting on its own window");
        assert_eq!(
            step.suggested_delay,
            Some(std::time::Duration::from_secs(10))
        );
        let controller = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(controller.state, AwsWorkerState::DetachVpcWaitForActive);
        let started = controller
            .wait_for_lambda_started_at
            .expect("the detach wait records its own start");
        assert!(chrono::Utc::now().signed_duration_since(started) < chrono::Duration::minutes(1));
    }

    /// A retry of a failed wait, which resumes in the wait state, measures a fresh window.
    /// Without the reset, a retry after the deadline passed would time out on its first poll.
    #[test]
    fn retry_resets_the_lambda_wait_start() {
        let mut controller = AwsWorkerController {
            state: AwsWorkerState::CreateWaitForActive,
            wait_for_lambda_started_at: Some(chrono::Utc::now() - chrono::Duration::hours(2)),
            ..Default::default()
        };

        // StackResourceState::retry_failed calls this on the last failed controller.
        ResourceController::reset_stay_count(&mut controller);

        assert_eq!(controller.wait_for_lambda_started_at, None);
        assert_eq!(controller.state, AwsWorkerState::CreateWaitForActive);
    }

    /// A function attached to a VPC waits up to 15 minutes for its Hyperplane ENI; any other
    /// function up to 5. The deadline is wall-clock time stored in the controller, so it
    /// survives a checkpoint reload.
    #[rstest]
    #[case::plain_within_budget(false, 4 * 60, true)]
    #[case::plain_past_budget(false, 5 * 60, false)]
    #[case::vpc_past_plain_budget(true, 10 * 60, true)]
    #[case::vpc_within_budget(true, 14 * 60 + 50, true)]
    #[case::vpc_past_budget(true, 15 * 60, false)]
    #[tokio::test]
    async fn lambda_create_wait_budget_depends_on_vpc_attachment(
        #[case] attached_to_vpc: bool,
        #[case] elapsed_seconds: i64,
        #[case] still_waiting: bool,
    ) {
        let mut read = lambda_read("Pending", "InProgress");
        read.state_reason_code = Some("Creating".to_string());
        read.state_reason = Some("The function is being created.".to_string());
        if attached_to_vpc {
            read.vpc_config = Some(
                alien_aws_clients::lambda::VpcConfig::builder()
                    .subnet_ids(vec!["subnet-test".to_string()])
                    .security_group_ids(vec!["sg-test".to_string()])
                    .build(),
            );
        }
        let started = chrono::Utc::now() - chrono::Duration::seconds(elapsed_seconds);
        let controller = AwsWorkerController {
            state: AwsWorkerState::CreateWaitForActive,
            arn: read.function_arn.clone(),
            wait_for_lambda_started_at: Some(started),
            ..Default::default()
        };
        // Persist and reload the deadline just as a later step does.
        let controller: AwsWorkerController =
            serde_json::from_value(serde_json::to_value(controller).unwrap()).unwrap();
        let mut executor = SingleControllerExecutor::builder()
            .resource(basic_function())
            .controller(controller)
            .platform(Platform::Aws)
            .service_provider(lambda_provider_reading(read))
            .with_test_dependencies()
            .build()
            .await
            .unwrap();

        let result = executor.step().await;

        let controller = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(controller.state, AwsWorkerState::CreateWaitForActive);
        if still_waiting {
            let step = result.expect("a pending function within its budget keeps waiting");
            assert_eq!(
                step.suggested_delay,
                Some(std::time::Duration::from_secs(if attached_to_vpc {
                    10
                } else {
                    3
                }))
            );
            assert_eq!(controller.wait_for_lambda_started_at, Some(started));
        } else {
            let error = result.expect_err("a pending function past its budget fails");
            assert_eq!(error.code, "CLOUD_RESOURCE_WAIT_TIMEOUT");
            let limit = if attached_to_vpc { 900 } else { 300 };
            // The waited time is read from the clock, so it may be a second past the case's.
            assert!(
                error.message.starts_with("Timed out after ")
                    && error.message.contains(&format!(
                        "s (limit {limit}s) waiting for Lambda function create of 'basic-func'. Still pending: "
                    )),
                "{}",
                error.message
            );
            assert!(
                error.message.ends_with(
                    "Still pending: State=Pending (Creating: The function is being created.), LastUpdateStatus=InProgress"
                ),
                "{}",
                error.message
            );
            assert_eq!(controller.wait_for_lambda_started_at, None);
        }
    }

    /// Attaching a network on update creates the Hyperplane ENI during the configuration
    /// update. The desired network selects the VPC budget even when Lambda's read does not
    /// list the subnets yet.
    #[tokio::test]
    async fn lambda_update_wait_uses_vpc_budget_for_desired_network() {
        let settings = existing_vpc_settings();
        let read = lambda_read("Active", "InProgress");
        let started = chrono::Utc::now() - chrono::Duration::seconds(10 * 60);
        let controller = AwsWorkerController {
            state: AwsWorkerState::UpdateConfigWaitForActive,
            arn: read.function_arn.clone(),
            wait_for_lambda_started_at: Some(started),
            ..Default::default()
        };
        let mut executor = SingleControllerExecutor::builder()
            .resource(basic_function())
            .controller(controller)
            .platform(Platform::Aws)
            .with_dependency(
                Network::new("default-network".into())
                    .settings(settings.network.clone().unwrap())
                    .build(),
                AwsNetworkController::mock_ready("vpc-test", 2),
            )
            .stack_settings(settings)
            .service_provider(lambda_provider_reading(read))
            .with_test_dependencies()
            .build()
            .await
            .unwrap();

        let step = executor
            .step()
            .await
            .expect("a VPC update ten minutes in keeps waiting");

        assert_eq!(
            step.suggested_delay,
            Some(std::time::Duration::from_secs(10))
        );
        let controller = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(controller.state, AwsWorkerState::UpdateConfigWaitForActive);
        assert_eq!(controller.wait_for_lambda_started_at, Some(started));
    }

    /// Test that verifies correct worker configuration parameters
    #[tokio::test]
    async fn test_worker_configuration_validation() {
        let worker = function_custom_config();
        let worker_name = format!("test-{}", worker.id);

        let mut mock_lambda = MockLambdaApi::new();

        // Validate worker creation request has correct parameters
        let worker_name_for_create = worker_name.clone();
        mock_lambda
            .expect_create_function()
            .withf(|request| {
                request.memory_size == Some(512)
                    && request.timeout == Some(120)
                    && request.package_type == "Image"
                    && request
                        .architectures
                        .as_ref()
                        .map(|a| a.contains(&"arm64".to_string()))
                        .unwrap_or(false)
            })
            .returning(move |_| Ok(create_successful_function_response(&worker_name_for_create)));

        let worker_name_for_get = worker_name.clone();
        mock_lambda
            .expect_get_function_configuration()
            .returning(move |_, _| Ok(create_successful_function_response(&worker_name_for_get)))
            .times(1);

        mock_lambda
            .expect_delete_function()
            .returning(|_, _| Ok(()));
        mock_lambda
            .expect_get_function_configuration()
            .returning(|_, _| {
                Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceNotFound {
                        resource_type: "Worker".to_string(),
                        resource_name: "test-worker".to_string(),
                    },
                ))
            });

        let mock_provider = setup_mock_service_provider(Arc::new(mock_lambda), None, None);

        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(mock_provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();

        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Running);
    }

    /// Test that verifies environment variables are correctly passed
    #[tokio::test]
    async fn test_environment_variable_handling() {
        let worker = function_with_env_vars();
        let worker_name = format!("test-{}", worker.id);

        let mut mock_lambda = MockLambdaApi::new();

        // Validate worker creation request has environment variables
        let worker_name_for_create = worker_name.clone();
        mock_lambda
            .expect_create_function()
            .withf(|request| {
                if let Some(env) = &request.environment {
                    if let Some(vars) = &env.variables {
                        vars.get("APP_ENV") == Some(&"production".to_string())
                            && vars.get("LOG_LEVEL") == Some(&"debug".to_string())
                            && vars.get("DB_NAME") == Some(&"myapp".to_string())
                    } else {
                        false
                    }
                } else {
                    false
                }
            })
            .returning(move |_| Ok(create_successful_function_response(&worker_name_for_create)));

        let worker_name_for_get = worker_name.clone();
        mock_lambda
            .expect_get_function_configuration()
            .returning(move |_, _| Ok(create_successful_function_response(&worker_name_for_get)))
            .times(1);

        mock_lambda
            .expect_delete_function()
            .returning(|_, _| Ok(()));
        mock_lambda
            .expect_get_function_configuration()
            .returning(|_, _| {
                Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceNotFound {
                        resource_type: "Worker".to_string(),
                        resource_name: "test-worker".to_string(),
                    },
                ))
            });

        let mock_provider = setup_mock_service_provider(Arc::new(mock_lambda), None, None);

        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(mock_provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();

        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Running);
    }

    /// The API gateway step deletes the mapping before the domain. A denial on the domain after
    /// the mapping is gone must not count as "nothing deleted": restoring the failed create then
    /// would resume a worker without its mapping. The removed mapping leaves state at once.
    #[tokio::test]
    async fn api_gateway_delete_denied_after_the_mapping_is_gone_is_not_nothing_deleted() {
        let mut mock_apigw = MockApiGatewayV2Api::new();
        mock_apigw
            .expect_delete_api_mapping()
            .times(1)
            .returning(|_, _| Ok(()));
        mock_apigw
            .expect_delete_domain_name()
            .times(1)
            .returning(|domain| {
                Err(AlienError::new(CloudClientErrorData::RemoteAccessDenied {
                    resource_type: "DomainName".to_string(),
                    resource_name: domain.to_string(),
                    message: "permission denied".to_string(),
                }))
            });
        // The domain is still readable, so the denied delete is a real denial.
        mock_apigw
            .expect_get_domain_name()
            .times(1)
            .returning(|domain| Ok(domain_with_tags(domain, HashMap::new())));
        mock_apigw.expect_delete_api().times(0);
        let provider = setup_mock_service_provider(
            Arc::new(MockLambdaApi::new()),
            None,
            Some(Arc::new(mock_apigw)),
        );

        let controller = AwsWorkerController {
            state: AwsWorkerState::DeletingApiGateway,
            arn: Some("arn:aws:lambda:us-east-1:123456789012:function:test".to_string()),
            api_id: Some("api-1".to_string()),
            api_mapping_id: Some("mapping-1".to_string()),
            domain_name: Some("api.example.com".to_string()),
            domain_confirmed: true,
            ..Default::default()
        };
        assert!(controller.nothing_deleted_yet());

        let mut executor = SingleControllerExecutor::builder()
            .resource(basic_function())
            .controller(controller)
            .platform(Platform::Aws)
            .service_provider(provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        executor
            .step()
            .await
            .expect_err("the domain delete is denied");

        let state = executor
            .internal_state::<AwsWorkerController>()
            .expect("worker controller");
        assert_eq!(
            state.api_mapping_id, None,
            "the deleted mapping leaves state"
        );
        assert_eq!(state.domain_name.as_deref(), Some("api.example.com"));
        assert_eq!(state.api_id.as_deref(), Some("api-1"));
        assert!(!state.nothing_deleted_yet());
    }
    // ─────────────── CUSTOM DOMAIN RECORDED BEFORE IT EXISTS ────────────────

    const DOMAIN: &str = "public-func.test.example.com";

    fn domain_with_tags(domain: &str, tags: HashMap<String, String>) -> DomainName {
        DomainName {
            domain_name: Some(domain.to_string()),
            domain_name_configurations: Some(vec![DomainNameConfiguration {
                certificate_arn: TEST_CERTIFICATE_ARN.to_string(),
                endpoint_type: "REGIONAL".to_string(),
                security_policy: "TLS_1_2".to_string(),
                api_gateway_domain_name: Some(
                    "d-1.execute-api.us-east-1.amazonaws.com".to_string(),
                ),
                hosted_zone_id: Some("Z1D633PJN98FT9".to_string()),
            }]),
            tags: Some(tags),
        }
    }

    fn not_found(resource_type: &str) -> AlienError<CloudClientErrorData> {
        AlienError::new(CloudClientErrorData::RemoteResourceNotFound {
            resource_type: resource_type.to_string(),
            resource_name: "missing".to_string(),
        })
    }

    type Calls = Arc<Mutex<Vec<String>>>;

    fn record(calls: &Calls, call: impl Into<String>) {
        calls.lock().unwrap().push(call.into());
    }

    /// The worker as a create that failed in `CreatingApiDomain` left it: the function and
    /// HTTP API exist; the domain name was recorded by `CreateStart` but never created.
    fn failed_at_creating_api_domain() -> AwsWorkerController {
        AwsWorkerController {
            state: AwsWorkerState::CreateFailed,
            arn: Some(
                "arn:aws:lambda:us-east-1:123456789012:function:test-public-func".to_string(),
            ),
            url: Some(format!("https://{DOMAIN}")),
            worker_name: Some("test-public-func".to_string()),
            fqdn: Some(DOMAIN.to_string()),
            certificate_id: Some("test-cert-id".to_string()),
            certificate_arn: Some(TEST_CERTIFICATE_ARN.to_string()),
            api_id: Some("api-1".to_string()),
            integration_id: Some("integration-1".to_string()),
            route_id: Some("route-1".to_string()),
            stage_name: Some("$default".to_string()),
            domain_name: Some(DOMAIN.to_string()),
            ..Default::default()
        }
    }

    /// Serialized as the previous version wrote it: it recorded the domain name before the
    /// create and had neither `domainConfirmed` nor `domainCreateToken`.
    fn saved_by_previous_version(controller: &AwsWorkerController) -> serde_json::Value {
        fn strip(value: &mut serde_json::Value) {
            if let Some(object) = value.as_object_mut() {
                object.remove("domainConfirmed");
                object.remove("domainCreateToken");
                object.values_mut().for_each(strip);
            }
        }
        let mut value = serialize_controller(controller).unwrap();
        strip(&mut value);
        let text = value.to_string();
        assert!(
            text.contains(DOMAIN) && !text.contains("domainConfirmed"),
            "{text}"
        );
        value
    }

    /// Lambda and ACM mocks for the delete of `test-public-func` and its imported certificate.
    fn delete_mocks(calls: &Calls) -> (MockLambdaApi, MockAcmApi) {
        let mut lambda = MockLambdaApi::new();
        let recorded = calls.clone();
        lambda
            .expect_delete_function()
            .withf(|name, _| name == "test-public-func")
            .times(1)
            .returning(move |_, _| {
                record(&recorded, "DeleteFunction");
                Ok(())
            });
        lambda
            .expect_get_function_configuration()
            .returning(|_, _| Err(not_found("Function")));
        let mut acm = MockAcmApi::new();
        let recorded = calls.clone();
        acm.expect_delete_certificate()
            .withf(|arn| arn == TEST_CERTIFICATE_ARN)
            .times(1)
            .returning(move |_| {
                record(&recorded, "DeleteCertificate");
                Ok(())
            });
        (lambda, acm)
    }

    /// API Gateway mock for a domain that does not exist: AWS answers the tag-conditioned read
    /// with `lookup_error`, and any domain delete is a test failure.
    fn apigw_without_domain(
        calls: &Calls,
        lookup_error: fn() -> AlienError<CloudClientErrorData>,
    ) -> MockApiGatewayV2Api {
        let mut apigw = MockApiGatewayV2Api::new();
        let recorded = calls.clone();
        apigw
            .expect_get_domain_name()
            .withf(|domain| domain == DOMAIN)
            .times(1)
            .returning(move |_| {
                record(&recorded, "GetDomainName");
                Err(lookup_error())
            });
        apigw.expect_delete_domain_name().times(0);
        apigw.expect_delete_api_mapping().times(0);
        let recorded = calls.clone();
        apigw
            .expect_delete_api()
            .withf(|api_id| api_id == "api-1")
            .times(1)
            .returning(move |_| {
                record(&recorded, "DeleteApi");
                Ok(())
            });
        apigw
    }

    fn provider(
        lambda: MockLambdaApi,
        acm: MockAcmApi,
        apigw: MockApiGatewayV2Api,
    ) -> Arc<MockPlatformServiceProvider> {
        let lambda = Arc::new(lambda);
        let acm = Arc::new(acm);
        let apigw = Arc::new(apigw);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_lambda_client()
            .returning(move |_| Ok(lambda.clone()));
        provider
            .expect_get_aws_acm_client()
            .returning(move |_| Ok(acm.clone()));
        provider
            .expect_get_aws_apigatewayv2_client()
            .returning(move |_| Ok(apigw.clone()));
        let logs = create_logs_mock_accepting_log_groups();
        provider
            .expect_get_aws_logs_client()
            .returning(move |_| Ok(logs.clone()));
        Arc::new(provider)
    }

    /// Stack state with the public worker failed in `CreatingApiDomain`, saved by the previous
    /// version, as on the deployment where this was found.
    fn state_after_failed_domain_create() -> StackState {
        let failed = failed_at_creating_api_domain();
        let mut checkpoint = failed.clone();
        checkpoint.state = AwsWorkerState::CreatingApiDomain;

        let mut state = StackState::new(Platform::Aws);
        state.resource_prefix = "test".to_string();
        let mut resource = StackResourceState::builder()
            .resource_type(Worker::RESOURCE_TYPE.to_string())
            .status(ResourceStatus::ProvisionFailed)
            .config(Resource::new(function_public_ingress()))
            .internal_state(saved_by_previous_version(&failed))
            .lifecycle(ResourceLifecycle::Live)
            .dependencies(vec![])
            .build();
        resource.last_failed_state = Some(saved_by_previous_version(&checkpoint));
        state.resources.insert("public-func".to_string(), resource);
        state
    }

    fn no_network_deployment_config() -> DeploymentConfig {
        DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(ExternalBindings::default())
            .allow_frozen_changes(false)
            .build()
    }

    /// The release that follows drops the public endpoint, so the failed create is replaced.
    /// Its delete must not send a domain delete (AWS answers 403 for a domain that does not
    /// exist), and must get through the API and the function so the new config is created.
    #[tokio::test]
    async fn replace_after_a_failed_domain_create_deletes_the_rest_and_proceeds() {
        let calls = Calls::default();
        let (lambda, acm) = delete_mocks(&calls);
        let apigw = apigw_without_domain(&calls, access_denied);

        let v2 = Worker::new("public-func".to_string())
            .code(WorkerCode::Image {
                image: "123456789012.dkr.ecr.us-east-1.amazonaws.com/public:latest".to_string(),
            })
            .permissions("default-profile".to_string())
            .build();
        let stack = Stack::new("worker-replace".to_string())
            .add(v2, ResourceLifecycle::Live)
            .build();
        let executor =
            StackExecutor::builder(&stack, ClientConfig::Aws(Box::new(AwsClientConfig::mock())))
                .deployment_config(&no_network_deployment_config())
                .service_provider(provider(lambda, acm, apigw))
                .build()
                .unwrap();

        let mut state = state_after_failed_domain_create();
        assert_eq!(executor.plan(&state).unwrap().replaces, ["public-func"]);

        for _ in 0..30 {
            state = executor.step(state).await.unwrap().next_state;
            let resource = &state.resources["public-func"];
            assert!(resource.error.is_none(), "{:?}", resource.error);
            if resource.status == ResourceStatus::Deleted {
                break;
            }
            assert_eq!(resource.status, ResourceStatus::Deleting);
        }
        assert_eq!(
            state.resources["public-func"].status,
            ResourceStatus::Deleted
        );
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "GetDomainName",
                "DeleteApi",
                "DeleteFunction",
                "DeleteCertificate"
            ]
        );

        // The planner may list the same create twice (deleted, and deleted with a changed
        // config); the step creates it once.
        let plan = executor.plan(&state).unwrap();
        assert!(
            !plan.creates.is_empty() && plan.creates.iter().all(|id| id == "public-func"),
            "{plan:?}"
        );
        assert!(plan.replaces.is_empty(), "{plan:?}");

        // The next step starts a fresh create with the new config. This stack leaves out the
        // worker's service account, so the create stops at its first step, before any AWS
        // call; what matters is that it starts from nothing the failed create recorded.
        state = executor.step(state).await.unwrap().next_state;
        let recreated = &state.resources["public-func"];
        assert!(recreated
            .config
            .downcast_ref::<Worker>()
            .unwrap()
            .public_endpoints
            .is_empty());
        let started = recreated
            .last_failed_state
            .as_ref()
            .expect("the new create's checkpoint");
        assert_eq!(started["state"], "createStart", "{started}");
        assert!(
            started["apiId"].is_null() && started["domainName"].is_null(),
            "{started}"
        );
        assert_eq!(
            recreated.error.as_ref().map(|error| error.code.as_str()),
            Some("DEPENDENCY_NOT_FOUND")
        );
        assert_eq!(calls.lock().unwrap().len(), 4, "no further deletes");
    }

    /// Tearing down the same worker deletes its HTTP API and function. The read of the missing
    /// domain is denied under the tag-conditioned grant, or not found with broader credentials.
    #[rstest]
    #[case::read_denied(access_denied)]
    #[case::read_not_found(|| not_found("DomainName"))]
    #[tokio::test]
    async fn teardown_after_a_failed_domain_create_deletes_the_api_and_function(
        #[case] lookup_error: fn() -> AlienError<CloudClientErrorData>,
    ) {
        let calls = Calls::default();
        let (lambda, acm) = delete_mocks(&calls);
        let apigw = apigw_without_domain(&calls, lookup_error);
        let executor = StackExecutor::for_deletion_with_service_provider(
            ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
            &no_network_deployment_config(),
            provider(lambda, acm, apigw),
            None,
        )
        .unwrap();

        let mut state = state_after_failed_domain_create();
        for _ in 0..30 {
            state = executor.step(state).await.unwrap().next_state;
            if state.resources["public-func"].status == ResourceStatus::Deleted {
                break;
            }
        }
        assert_eq!(
            state.resources["public-func"].status,
            ResourceStatus::Deleted
        );
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "GetDomainName",
                "DeleteApi",
                "DeleteFunction",
                "DeleteCertificate"
            ]
        );
    }

    /// The current version: a failed domain create leaves its token and an unconfirmed name,
    /// and the delete checks the name instead of deleting it.
    #[tokio::test]
    async fn failed_domain_create_is_recorded_unconfirmed_and_delete_checks_it_first() {
        let calls = Calls::default();
        let (lambda, acm) = delete_mocks(&calls);
        let mut apigw = apigw_without_domain(&calls, access_denied);
        let recorded = calls.clone();
        apigw
            .expect_create_domain_name()
            .times(1)
            .returning(move |request| {
                record(&recorded, "CreateDomainName");
                assert!(request
                    .tags
                    .as_ref()
                    .is_some_and(|tags| tags.contains_key("CreateAttempt")));
                Err(AlienError::new(CloudClientErrorData::InvalidInput {
                    message: "Certificate is not issued".to_string(),
                    field_name: None,
                }))
            });

        let mut controller = failed_at_creating_api_domain();
        controller.state = AwsWorkerState::CreatingApiDomain;
        let mut executor = SingleControllerExecutor::builder()
            .resource(function_public_ingress())
            .controller(controller)
            .platform(Platform::Aws)
            .service_provider(provider(lambda, acm, apigw))
            .build()
            .await
            .unwrap();

        executor.step().await.expect("records the create token");
        executor.step().await.expect_err("the domain create fails");
        let failed = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(failed.domain_name.as_deref(), Some(DOMAIN));
        assert!(!failed.domain_confirmed);
        assert!(failed.domain_create_token.is_some());

        executor.delete().unwrap();
        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Deleted);
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "CreateDomainName",
                "GetDomainName",
                "DeleteApi",
                "DeleteFunction",
                "DeleteCertificate"
            ]
        );
    }

    /// Runs the API Gateway delete step for a basic worker whose domain name was recorded but
    /// never confirmed, with `get_domain_name` answering `domain`.
    async fn delete_step_with_unconfirmed_domain(
        domain: DomainName,
        expected_domain_deletes: usize,
    ) -> AwsWorkerController {
        let mut apigw = MockApiGatewayV2Api::new();
        apigw
            .expect_get_domain_name()
            .withf(|name| name == "api.example.com")
            .times(1)
            .returning(move |_| Ok(domain.clone()));
        apigw
            .expect_delete_domain_name()
            .withf(|name| name == "api.example.com")
            .times(expected_domain_deletes)
            .returning(|_| Ok(()));
        let provider = setup_mock_service_provider(
            Arc::new(MockLambdaApi::new()),
            None,
            Some(Arc::new(apigw)),
        );

        let mut executor = SingleControllerExecutor::builder()
            .resource(basic_function())
            .controller(AwsWorkerController {
                state: AwsWorkerState::DeletingApiGateway,
                domain_name: Some("api.example.com".to_string()),
                ..Default::default()
            })
            .platform(Platform::Aws)
            .service_provider(provider)
            .build()
            .await
            .unwrap();
        executor
            .step()
            .await
            .expect("the API Gateway delete step succeeds");
        let state = executor
            .internal_state::<AwsWorkerController>()
            .unwrap()
            .clone();
        assert_eq!(state.state, AwsWorkerState::DeletingEventSourceMappings);
        assert_eq!(state.domain_name, None);
        state
    }

    /// A domain a lost create response left behind carries our tags: it is ours and deleted.
    #[tokio::test]
    async fn unconfirmed_domain_carrying_our_tags_is_deleted() {
        let mut tags = standard_resource_tags("test", &basic_function().id);
        tags.insert("CreateAttempt".to_string(), "any".to_string());
        let state =
            delete_step_with_unconfirmed_domain(domain_with_tags("api.example.com", tags), 1).await;
        assert!(state.delete_removed_something);
    }

    /// A domain with the same name that is not this worker's is never deleted.
    #[rstest]
    #[case::untagged(HashMap::new())]
    #[case::other_resource(standard_resource_tags("test", "other-worker"))]
    #[case::other_stack(standard_resource_tags("other", &basic_function().id))]
    #[tokio::test]
    async fn unconfirmed_domain_without_our_tags_is_left_alone(
        #[case] tags: HashMap<String, String>,
    ) {
        let state =
            delete_step_with_unconfirmed_domain(domain_with_tags("api.example.com", tags), 0).await;
        assert!(!state.delete_removed_something);
    }

    /// A streaming (REST) worker that failed in `CreatingRestDomain`: the domain is checked
    /// through the REST API, no base path mapping or domain delete is sent, and the REST API
    /// is deleted.
    #[tokio::test]
    async fn rest_worker_with_a_never_created_domain_deletes_its_rest_api() {
        let mut rest = MockApiGatewayApi::new();
        rest.expect_get_domain_name()
            .withf(|name| name == "stream.example.com")
            .times(1)
            .returning(|_| Err(access_denied()));
        rest.expect_delete_base_path_mapping().times(0);
        rest.expect_delete_domain_name().times(0);
        rest.expect_delete_rest_api()
            .withf(|id| id == "rest-1")
            .times(1)
            .returning(|_| Ok(()));
        let rest = Arc::new(rest);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_apigateway_client()
            .returning(move |_| Ok(rest.clone()));

        let worker = Worker::new("stream-func".to_string())
            .code(WorkerCode::Image {
                image: "123456789012.dkr.ecr.us-east-1.amazonaws.com/stream:latest".to_string(),
            })
            .permissions("default-profile".to_string())
            .environment(HashMap::from([(
                "WORKER_RESPONSE_STREAMING".to_string(),
                "true".to_string(),
            )]))
            .public_endpoint(WorkerPublicEndpoint {
                name: "api".to_string(),
                host_label: None,
                wildcard_subdomains: false,
            })
            .build();
        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController {
                state: AwsWorkerState::DeletingApiGateway,
                rest_api_id: Some("rest-1".to_string()),
                stage_name: Some("prod".to_string()),
                domain_name: Some("stream.example.com".to_string()),
                ..Default::default()
            })
            .platform(Platform::Aws)
            .service_provider(Arc::new(provider))
            .build()
            .await
            .unwrap();
        executor
            .step()
            .await
            .expect("the API Gateway delete step succeeds");
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.state, AwsWorkerState::DeletingEventSourceMappings);
        assert_eq!(state.domain_name, None);
        assert_eq!(state.rest_api_id, None);
    }

    /// A confirmed object can be gone too (deleted out of band, or by an earlier attempt whose
    /// response was lost). Its tag-scoped delete is denied, the read granted on untagged APIs
    /// answers NotFound, and the delete goes on to the next object instead of ending there.
    #[tokio::test]
    async fn denied_delete_of_an_api_that_is_gone_continues_to_the_function() {
        let calls = Calls::default();
        let (lambda, acm) = delete_mocks(&calls);
        let mut apigw = MockApiGatewayV2Api::new();
        let recorded = calls.clone();
        apigw.expect_delete_api().times(1).returning(move |_| {
            record(&recorded, "DeleteApi");
            Err(access_denied())
        });
        let recorded = calls.clone();
        apigw.expect_get_api().times(1).returning(move |_| {
            record(&recorded, "GetApi");
            Err(not_found("API"))
        });

        let mut controller = failed_at_creating_api_domain();
        controller.domain_name = None;
        let mut executor = SingleControllerExecutor::builder()
            .resource(function_public_ingress())
            .controller(controller)
            .platform(Platform::Aws)
            .service_provider(provider(lambda, acm, apigw))
            .build()
            .await
            .unwrap();
        executor.delete().unwrap();
        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Deleted);
        assert_eq!(
            *calls.lock().unwrap(),
            ["DeleteApi", "GetApi", "DeleteFunction", "DeleteCertificate"]
        );
    }

    /// On a role set up before the read was granted on untagged APIs, the read of a gone API is
    /// denied like its delete. Nothing confirms it is gone, so the denial is returned and the API
    /// id kept, and the function is not deleted.
    #[tokio::test]
    async fn denied_delete_of_an_api_whose_read_is_denied_too_is_an_error() {
        let calls = Calls::default();
        let mut lambda = MockLambdaApi::new();
        lambda.expect_delete_function().times(0);
        let mut acm = MockAcmApi::new();
        acm.expect_delete_certificate().times(0);
        let mut apigw = MockApiGatewayV2Api::new();
        let recorded = calls.clone();
        apigw.expect_delete_api().returning(move |_| {
            record(&recorded, "DeleteApi");
            Err(access_denied())
        });
        let recorded = calls.clone();
        apigw.expect_get_api().returning(move |_| {
            record(&recorded, "GetApi");
            Err(access_denied())
        });

        let mut controller = failed_at_creating_api_domain();
        controller.domain_name = None;
        let mut executor = SingleControllerExecutor::builder()
            .resource(function_public_ingress())
            .controller(controller)
            .platform(Platform::Aws)
            .service_provider(provider(lambda, acm, apigw))
            .build()
            .await
            .unwrap();
        executor.delete().unwrap();
        let error = executor
            .run_until_terminal()
            .await
            .expect_err("the denial stands");

        assert!(
            error_chain_codes(&error).contains(&"REMOTE_ACCESS_DENIED".to_string()),
            "{error:?}"
        );
        assert!(error.retryable, "the denial may still be transient");
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(
            state.api_id.as_deref(),
            Some("api-1"),
            "the API id is kept for a retry"
        );
        assert_eq!(*calls.lock().unwrap(), ["DeleteApi", "GetApi"]);
    }

    /// When the API is still readable, its denied delete is real and is returned.
    #[tokio::test]
    async fn denied_delete_of_an_api_that_still_exists_is_an_error() {
        let mut apigw = MockApiGatewayV2Api::new();
        apigw
            .expect_delete_api()
            .times(1)
            .returning(|_| Err(access_denied()));
        apigw.expect_get_api().times(1).returning(|_| {
            Ok(Api {
                api_id: Some("api-1".to_string()),
                api_endpoint: None,
                name: None,
                protocol_type: None,
            })
        });
        let provider = setup_mock_service_provider(
            Arc::new(MockLambdaApi::new()),
            None,
            Some(Arc::new(apigw)),
        );
        let mut executor = SingleControllerExecutor::builder()
            .resource(basic_function())
            .controller(AwsWorkerController {
                state: AwsWorkerState::DeletingApiGateway,
                api_id: Some("api-1".to_string()),
                ..Default::default()
            })
            .platform(Platform::Aws)
            .service_provider(provider)
            .build()
            .await
            .unwrap();
        let error = executor.step().await.expect_err("the denial is real");
        assert!(
            error_chain_codes(&error).contains(&"REMOTE_ACCESS_DENIED".to_string()),
            "{error:?}"
        );
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.api_id.as_deref(), Some("api-1"));
    }

    fn error_chain_codes(error: &AlienError<crate::error::ErrorData>) -> Vec<String> {
        let mut codes = vec![error.code.clone()];
        let mut source = error.source.as_deref();
        while let Some(inner) = source {
            codes.push(inner.code.clone());
            source = inner.source.as_deref();
        }
        codes
    }

    /// API Gateway as the tests below see it: at most one domain named `DOMAIN`, with its tags.
    type DomainWorld = Arc<Mutex<Option<HashMap<String, String>>>>;

    /// A V2 client over `world`: CreateDomainName stores the domain (or answers
    /// ConflictException when one exists) and GetDomainName reads it. While `lose_responses`
    /// is above zero, a create that AWS accepted answers 503 instead, as a lost response does.
    fn domain_world_provider(
        world: DomainWorld,
        creates: Arc<Mutex<Vec<HashMap<String, String>>>>,
        lose_responses: usize,
    ) -> Arc<MockPlatformServiceProvider> {
        let mut apigw = MockApiGatewayV2Api::new();
        let created = world.clone();
        let mut lose_responses = lose_responses;
        apigw.expect_create_domain_name().returning(move |request| {
            let tags = request.tags.clone().unwrap();
            creates.lock().unwrap().push(tags.clone());
            let mut domain = created.lock().unwrap();
            if domain.is_some() {
                return Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceConflict {
                        resource_type: "ApiGateway".to_string(),
                        resource_name: DOMAIN.to_string(),
                        message: "already exists".to_string(),
                    },
                ));
            }
            *domain = Some(tags.clone());
            if lose_responses > 0 {
                lose_responses -= 1;
                return Err(AlienError::new(
                    CloudClientErrorData::RemoteServiceUnavailable {
                        message: "connection reset".to_string(),
                    },
                ));
            }
            Ok(domain_with_tags(DOMAIN, tags))
        });
        apigw
            .expect_get_domain_name()
            .returning(move |name| match world.lock().unwrap().clone() {
                Some(tags) => Ok(domain_with_tags(name, tags)),
                None => Err(not_found("DomainName")),
            });
        setup_mock_service_provider(Arc::new(MockLambdaApi::new()), None, Some(Arc::new(apigw)))
    }

    async fn domain_executor(
        controller: AwsWorkerController,
        provider: Arc<MockPlatformServiceProvider>,
    ) -> SingleControllerExecutor {
        SingleControllerExecutor::builder()
            .resource(function_public_ingress())
            .controller(controller)
            .platform(Platform::Aws)
            .service_provider(provider)
            .build()
            .await
            .unwrap()
    }

    fn at_creating_api_domain() -> AwsWorkerController {
        let mut controller = failed_at_creating_api_domain();
        controller.state = AwsWorkerState::CreatingApiDomain;
        controller
    }

    /// The token is saved by a step of its own, before the step that calls create.
    #[tokio::test]
    async fn domain_create_token_is_saved_before_the_create_step() {
        let world = DomainWorld::default();
        let creates = Arc::new(Mutex::new(Vec::new()));
        let mut executor = domain_executor(
            at_creating_api_domain(),
            domain_world_provider(world.clone(), creates.clone(), 0),
        )
        .await;

        executor.step().await.expect("records the token");
        let saved = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(saved.state, AwsWorkerState::CreatingApiDomain);
        let token = saved.domain_create_token.clone().expect("token saved");
        assert!(
            creates.lock().unwrap().is_empty(),
            "no create in the token step"
        );

        executor.step().await.expect("creates the domain");
        assert_eq!(
            creates.lock().unwrap()[0].get("CreateAttempt"),
            Some(&token)
        );
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.state, AwsWorkerState::CreatingApiMapping);
        assert!(state.domain_confirmed);
    }

    /// AWS creates the domain but the process stops before the create step is saved. The
    /// controller restarts from the checkpoint saved before that step, which already holds the
    /// token, so the retry recognizes the domain as its own.
    #[tokio::test]
    async fn domain_created_before_a_crash_is_adopted_from_the_previous_checkpoint() {
        let world = DomainWorld::default();
        let creates = Arc::new(Mutex::new(Vec::new()));
        let provider = domain_world_provider(world.clone(), creates.clone(), 0);
        let mut executor = domain_executor(at_creating_api_domain(), provider.clone()).await;

        executor.step().await.expect("records the token");
        let checkpoint = executor
            .internal_state::<AwsWorkerController>()
            .unwrap()
            .clone();
        executor.step().await.expect("AWS accepts the create");
        assert!(world.lock().unwrap().is_some());
        drop(executor);

        let mut restarted = domain_executor(checkpoint, provider).await;
        restarted
            .step()
            .await
            .expect("the retry adopts its own domain");
        let state = restarted.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.state, AwsWorkerState::CreatingApiMapping);
        assert_eq!(state.domain_name.as_deref(), Some(DOMAIN));
        assert!(state.domain_confirmed);
        assert!(state.load_balancer.is_some());
        let creates = creates.lock().unwrap();
        assert_eq!(
            creates.len(),
            2,
            "the retry's create is answered ConflictException"
        );
        assert_eq!(creates[0], creates[1], "both carry the saved token");
    }

    /// The first create reaches AWS but its response is lost; the retry adopts the domain.
    #[tokio::test]
    async fn lost_domain_create_response_is_adopted_by_its_create_token() {
        let world = DomainWorld::default();
        let creates = Arc::new(Mutex::new(Vec::new()));
        let mut executor = domain_executor(
            at_creating_api_domain(),
            domain_world_provider(world.clone(), creates.clone(), 1),
        )
        .await;

        executor.step().await.expect("records the token");
        executor.step().await.expect_err("the response is lost");
        executor
            .step()
            .await
            .expect("the retry adopts its own domain");
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.state, AwsWorkerState::CreatingApiMapping);
        assert!(state.domain_confirmed);
        let creates = creates.lock().unwrap();
        assert_eq!(creates.len(), 2);
        assert_eq!(creates[0], creates[1]);
    }

    /// Same name and ownership tags, but another create's token: a leftover from an earlier
    /// instance is not adopted.
    #[tokio::test]
    async fn domain_from_another_create_attempt_is_not_adopted() {
        let mut leftover = standard_resource_tags("test", "public-func");
        leftover.insert("CreateAttempt".to_string(), "another-attempt".to_string());
        let world: DomainWorld = Arc::new(Mutex::new(Some(leftover)));
        let creates = Arc::new(Mutex::new(Vec::new()));
        let mut executor = domain_executor(
            at_creating_api_domain(),
            domain_world_provider(world, creates, 0),
        )
        .await;

        executor.step().await.expect("records the token");
        executor
            .step()
            .await
            .expect_err("the domain is not this create's");
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert!(!state.domain_confirmed);
        assert!(state.load_balancer.is_none());
    }

    // ─────────────── FUNCTION CREATE TOKEN ────────────────

    /// Lambda as the tests below see it: at most one function, the private worker's, with the
    /// tags it was created with.
    type FunctionWorld = Arc<Mutex<Option<HashMap<String, String>>>>;

    /// How GetFunction answers in the tests below.
    #[derive(Clone, Copy)]
    enum FunctionRead {
        Allowed,
        Denied,
    }

    /// A Lambda client over `world`. CreateFunction stores the function, or answers
    /// ResourceConflictException when one exists. While `lose_responses` is above zero, a create
    /// that Lambda accepted fails with a dropped connection instead, as a lost response does.
    /// Every CreateFunction's tags are recorded in `creates`.
    fn function_world_lambda(
        world: FunctionWorld,
        creates: Arc<Mutex<Vec<HashMap<String, String>>>>,
        lose_responses: usize,
        read: FunctionRead,
    ) -> MockLambdaApi {
        let name = format!("test-{}", function_private_ingress().id);
        let mut lambda = MockLambdaApi::new();
        let created = world.clone();
        let create_name = name.clone();
        let mut lose_responses = lose_responses;
        lambda.expect_create_function().returning(move |request| {
            let tags = request.tags.clone().unwrap();
            creates.lock().unwrap().push(tags.clone());
            let mut function = created.lock().unwrap();
            if function.is_some() {
                return Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceConflict {
                        resource_type: "Function".to_string(),
                        resource_name: create_name.clone(),
                        message: format!("Function already exist: {create_name}"),
                    },
                ));
            }
            *function = Some(tags);
            if lose_responses > 0 {
                lose_responses -= 1;
                return Err(AlienError::new(CloudClientErrorData::HttpRequestFailed {
                    message: "connection closed before message completed".to_string(),
                }));
            }
            Ok(create_successful_function_response(&create_name))
        });
        let read_world = world.clone();
        let get_name = name.clone();
        lambda.expect_get_function().returning(move |_| match read {
            FunctionRead::Denied => {
                Err(AlienError::new(CloudClientErrorData::RemoteAccessDenied {
                    resource_type: "Function".to_string(),
                    resource_name: get_name.clone(),
                    message: "permission denied".to_string(),
                }))
            }
            FunctionRead::Allowed => match read_world.lock().unwrap().clone() {
                Some(tags) => Ok(GetFunctionResponse {
                    configuration: create_successful_function_response(&get_name),
                    tags: Some(tags),
                }),
                None => Err(not_found("Function")),
            },
        });
        lambda
            .expect_get_function_configuration()
            .returning(move |_, _| Ok(create_successful_function_response(&name)));
        lambda
    }

    async fn function_executor(
        controller: AwsWorkerController,
        lambda: MockLambdaApi,
    ) -> SingleControllerExecutor {
        SingleControllerExecutor::builder()
            .resource(function_private_ingress())
            .controller(controller)
            .platform(Platform::Aws)
            .service_provider(setup_mock_service_provider(Arc::new(lambda), None, None))
            .with_test_dependencies()
            .build()
            .await
            .unwrap()
    }

    fn function_arn() -> String {
        format!(
            "arn:aws:lambda:us-east-1:123456789012:function:test-{}",
            function_private_ingress().id
        )
    }

    /// The token is saved by a step of its own, before the step that calls CreateFunction, and
    /// the create carries it.
    #[tokio::test]
    async fn function_create_token_is_saved_before_the_create_step() {
        let world = FunctionWorld::default();
        let creates = Arc::new(Mutex::new(Vec::new()));
        let mut executor = function_executor(
            AwsWorkerController::default(),
            function_world_lambda(world, creates.clone(), 0, FunctionRead::Allowed),
        )
        .await;

        executor.step().await.expect("records the token");
        let saved = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(saved.state, AwsWorkerState::CreateStart);
        let token = saved.function_create_token.clone().expect("token saved");
        assert!(
            creates.lock().unwrap().is_empty(),
            "no create in the token step"
        );

        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Running);
        let creates = creates.lock().unwrap();
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0].get("CreateAttempt"), Some(&token));
    }

    /// Lambda creates the function but the response is lost. The retry's CreateFunction is
    /// answered ResourceConflictException, and the worker adopts the function its own create
    /// made instead of failing on every retry.
    #[tokio::test]
    async fn lost_function_create_response_is_adopted_by_its_create_token() {
        let world = FunctionWorld::default();
        let creates = Arc::new(Mutex::new(Vec::new()));
        let mut executor = function_executor(
            AwsWorkerController::default(),
            function_world_lambda(world.clone(), creates.clone(), 1, FunctionRead::Allowed),
        )
        .await;

        executor.step().await.expect("records the token");
        executor.step().await.expect_err("the response is lost");
        assert!(world.lock().unwrap().is_some(), "Lambda made the function");
        executor
            .step()
            .await
            .expect("the retry adopts its own function");
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.state, AwsWorkerState::CreateWaitForActive);
        assert_eq!(state.arn.as_deref(), Some(function_arn().as_str()));

        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Running);
        let creates = creates.lock().unwrap();
        assert_eq!(creates.len(), 2);
        assert_eq!(creates[0], creates[1], "both creates carry the saved token");
    }

    /// Lambda creates the function but the process stops before the create step is saved. The
    /// controller restarts from the checkpoint saved before that step, which already holds the
    /// token, so the retry recognizes the function as its own.
    #[tokio::test]
    async fn function_created_before_a_crash_is_adopted_from_the_previous_checkpoint() {
        let world = FunctionWorld::default();
        let creates = Arc::new(Mutex::new(Vec::new()));
        let mut executor = function_executor(
            AwsWorkerController::default(),
            function_world_lambda(world.clone(), creates.clone(), 0, FunctionRead::Allowed),
        )
        .await;

        executor.step().await.expect("records the token");
        let checkpoint = executor
            .internal_state::<AwsWorkerController>()
            .unwrap()
            .clone();
        executor.step().await.expect("Lambda accepts the create");
        assert!(world.lock().unwrap().is_some());
        drop(executor);

        let mut restarted = function_executor(
            checkpoint,
            function_world_lambda(world, creates.clone(), 0, FunctionRead::Allowed),
        )
        .await;
        restarted.run_until_terminal().await.unwrap();
        assert_eq!(restarted.status(), ResourceStatus::Running);
        let state = restarted.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.arn.as_deref(), Some(function_arn().as_str()));
        assert_eq!(creates.lock().unwrap().len(), 2);
    }

    /// A function with this worker's name that this create did not make stays an error: one
    /// left by another create attempt (same ownership tags, another token), one without our
    /// tags, and one the role is not allowed to read (reads are granted only on functions
    /// tagged for this stack).
    #[rstest]
    #[case::another_attempt(Some("another-attempt"), true, FunctionRead::Allowed)]
    #[case::untagged(None, false, FunctionRead::Allowed)]
    #[case::read_denied(None, false, FunctionRead::Denied)]
    #[tokio::test]
    async fn function_from_another_create_is_not_adopted(
        #[case] token: Option<&str>,
        #[case] ownership_tags: bool,
        #[case] read: FunctionRead,
    ) {
        let worker_id = function_private_ingress().id;
        let mut tags = if ownership_tags {
            standard_resource_tags("test", &worker_id)
        } else {
            HashMap::new()
        };
        if let Some(token) = token {
            tags.insert("CreateAttempt".to_string(), token.to_string());
        }
        let world: FunctionWorld = Arc::new(Mutex::new(Some(tags)));
        let creates = Arc::new(Mutex::new(Vec::new()));
        let mut executor = function_executor(
            AwsWorkerController::default(),
            function_world_lambda(world, creates, 0, read),
        )
        .await;

        executor.step().await.expect("records the token");
        let error = executor
            .step()
            .await
            .expect_err("the function is not this create's");
        assert!(
            error.message.contains("was not created by this worker"),
            "{error:?}"
        );
        assert!(
            error_chain_codes(&error).contains(&"REMOTE_RESOURCE_CONFLICT".to_string()),
            "{error:?}"
        );
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.state, AwsWorkerState::CreateStart);
        assert!(state.arn.is_none());
    }

    // ─────────────── CERTIFICATE IMPORT TOKEN ────────────────

    /// ACM as the tests below see it: the imported certificates, by ARN, with their tags.
    type CertificateWorld = Arc<Mutex<Vec<(String, Vec<Tag>)>>>;

    fn imported_certificate_arn(n: usize) -> String {
        format!("arn:aws:acm:us-east-1:123456789012:certificate/imported-{n}")
    }

    /// The ACM calls a test made, in order.
    #[derive(Clone, Default)]
    struct AcmCalls {
        imports: Arc<Mutex<Vec<Vec<Tag>>>>,
        deletes: Calls,
    }

    /// An ACM client over `world`. ImportCertificate stores a new certificate; while
    /// `lose_responses` is above zero, an import ACM accepted answers 503 instead, as a lost
    /// response does. With `list_denied`, ListCertificates is denied, as for a role installed
    /// before it was granted.
    fn certificate_world_acm(
        world: CertificateWorld,
        calls: AcmCalls,
        lose_responses: usize,
        list_denied: bool,
    ) -> MockAcmApi {
        let mut acm = MockAcmApi::new();
        let stored = world.clone();
        let imports = calls.imports.clone();
        let mut lose_responses = lose_responses;
        acm.expect_import_certificate().returning(move |request| {
            let tags = request.tags.clone().unwrap_or_default();
            imports.lock().unwrap().push(tags.clone());
            let mut certificates = stored.lock().unwrap();
            let arn = imported_certificate_arn(certificates.len() + 1);
            certificates.push((arn.clone(), tags));
            if lose_responses > 0 {
                lose_responses -= 1;
                return Err(AlienError::new(
                    CloudClientErrorData::RemoteServiceUnavailable {
                        message: "connection reset".to_string(),
                    },
                ));
            }
            Ok(ImportCertificateResponse {
                certificate_arn: arn,
            })
        });
        let listed = world.clone();
        acm.expect_list_certificates().returning(move |request| {
            if list_denied {
                return Err(access_denied());
            }
            assert_eq!(
                request
                    .includes
                    .and_then(|includes| includes.key_types)
                    .map(|types| types.len()),
                Some(7),
                "every key type is listed"
            );
            Ok(ListCertificatesResponse {
                certificate_summary_list: listed
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(arn, _)| CertificateSummary {
                        certificate_arn: Some(arn.clone()),
                        domain_name: Some(DOMAIN.to_string()),
                        status: Some("ISSUED".to_string()),
                        certificate_type: Some("IMPORTED".to_string()),
                        key_algorithm: Some("EC-prime256v1".to_string()),
                        in_use: Some(false),
                        imported_at: None,
                    })
                    .collect(),
                next_token: None,
            })
        });
        let tagged = world.clone();
        acm.expect_list_tags_for_certificate()
            .returning(move |arn| {
                tagged
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(stored, _)| stored == arn)
                    .map(|(_, tags)| tags.clone())
                    .ok_or_else(|| not_found("Certificate"))
            });
        let removed = world.clone();
        let deletes = calls.deletes.clone();
        acm.expect_delete_certificate().returning(move |arn| {
            record(&deletes, arn);
            let mut certificates = removed.lock().unwrap();
            let before = certificates.len();
            certificates.retain(|(stored, _)| stored != arn);
            if certificates.len() == before {
                return Err(not_found("Certificate"));
            }
            Ok(())
        });
        acm.expect_describe_certificate()
            .returning(|_| Err(not_found("Certificate")));
        acm
    }

    /// The worker at `ImportingCertificate`: the function exists and the domain metadata says
    /// the platform-issued certificate is ready.
    fn at_importing_certificate() -> AwsWorkerController {
        AwsWorkerController {
            state: AwsWorkerState::ImportingCertificate,
            arn: Some(
                "arn:aws:lambda:us-east-1:123456789012:function:test-public-func".to_string(),
            ),
            url: Some(format!("https://{DOMAIN}")),
            worker_name: Some("test-public-func".to_string()),
            fqdn: Some(DOMAIN.to_string()),
            certificate_id: Some("test-cert-id".to_string()),
            domain_name: Some(DOMAIN.to_string()),
            ..Default::default()
        }
    }

    async fn certificate_executor(
        controller: AwsWorkerController,
        acm: MockAcmApi,
    ) -> SingleControllerExecutor {
        SingleControllerExecutor::builder()
            .resource(function_public_ingress())
            .controller(controller)
            .platform(Platform::Aws)
            .service_provider(setup_mock_service_provider(
                Arc::new(MockLambdaApi::new()),
                Some(Arc::new(acm)),
                None,
            ))
            .domain_metadata(create_test_domain_metadata("public-func"))
            .build()
            .await
            .unwrap()
    }

    fn import_token(tags: &[Tag]) -> Option<&str> {
        tags.iter()
            .find(|tag| tag.key == "CreateAttempt")
            .map(|tag| tag.value.as_str())
    }

    /// The token is saved by a step of its own, before the step that imports, and the import
    /// carries it next to the worker's ownership tags.
    #[tokio::test]
    async fn certificate_import_token_is_saved_before_the_import_step() {
        let world = CertificateWorld::default();
        let calls = AcmCalls::default();
        let mut executor = certificate_executor(
            at_importing_certificate(),
            certificate_world_acm(world.clone(), calls.clone(), 0, false),
        )
        .await;

        executor.step().await.expect("records the token");
        let saved = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(saved.state, AwsWorkerState::ImportingCertificate);
        let token = saved.certificate_import_token.clone().expect("token saved");
        assert!(
            calls.imports.lock().unwrap().is_empty(),
            "no import in the token step"
        );

        executor.step().await.expect("imports the certificate");
        let imports = calls.imports.lock().unwrap();
        assert_eq!(imports.len(), 1);
        assert_eq!(import_token(&imports[0]), Some(token.as_str()));
        for (key, value) in standard_resource_tags("test", "public-func") {
            assert!(
                imports[0].contains(&Tag {
                    key: key.clone(),
                    value
                }),
                "ownership tag {key} is on the import"
            );
        }
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.state, AwsWorkerState::CreatingApiGateway);
        assert_eq!(
            state.certificate_arn.as_deref(),
            Some(imported_certificate_arn(1).as_str())
        );
        assert_eq!(
            state.certificate_issued_at.as_deref(),
            Some("2024-01-01T00:00:00Z")
        );
    }

    /// ACM imports the certificate but the process stops before the import step is saved. The
    /// controller restarts from the checkpoint saved before that step, which holds the token,
    /// and adopts the certificate instead of importing a second one.
    #[tokio::test]
    async fn certificate_imported_before_a_crash_is_adopted_from_the_previous_checkpoint() {
        let world = CertificateWorld::default();
        let calls = AcmCalls::default();
        let mut executor = certificate_executor(
            at_importing_certificate(),
            certificate_world_acm(world.clone(), calls.clone(), 0, false),
        )
        .await;
        executor.step().await.expect("records the token");
        let checkpoint = executor
            .internal_state::<AwsWorkerController>()
            .unwrap()
            .clone();
        executor.step().await.expect("ACM accepts the import");
        drop(executor);

        let mut restarted = certificate_executor(
            checkpoint,
            certificate_world_acm(world.clone(), calls.clone(), 0, false),
        )
        .await;
        restarted
            .step()
            .await
            .expect("the retry adopts its own certificate");
        let state = restarted.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.state, AwsWorkerState::CreatingApiGateway);
        assert_eq!(
            state.certificate_arn.as_deref(),
            Some(imported_certificate_arn(1).as_str())
        );
        assert_eq!(calls.imports.lock().unwrap().len(), 1, "no second import");
        assert_eq!(world.lock().unwrap().len(), 1);
    }

    /// The import reaches ACM but its response is lost; the retry adopts the certificate.
    #[tokio::test]
    async fn lost_certificate_import_response_is_adopted_by_its_token() {
        let world = CertificateWorld::default();
        let calls = AcmCalls::default();
        let mut executor = certificate_executor(
            at_importing_certificate(),
            certificate_world_acm(world.clone(), calls.clone(), 1, false),
        )
        .await;

        executor.step().await.expect("records the token");
        executor.step().await.expect_err("the response is lost");
        let failed = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(failed.certificate_arn, None);
        assert!(failed.certificate_import_token.is_some());
        executor
            .step()
            .await
            .expect("the retry adopts its own certificate");
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.state, AwsWorkerState::CreatingApiGateway);
        assert_eq!(
            state.certificate_arn.as_deref(),
            Some(imported_certificate_arn(1).as_str())
        );
        assert_eq!(calls.imports.lock().unwrap().len(), 1);
    }

    /// A leftover certificate with this worker's ownership tags but another import's token is
    /// not adopted.
    #[tokio::test]
    async fn certificate_from_another_import_is_not_adopted() {
        let mut leftover: Vec<Tag> = standard_resource_tags("test", "public-func")
            .into_iter()
            .map(|(key, value)| Tag { key, value })
            .collect();
        leftover.push(Tag {
            key: "CreateAttempt".to_string(),
            value: "another-import".to_string(),
        });
        let world: CertificateWorld =
            Arc::new(Mutex::new(vec![(imported_certificate_arn(1), leftover)]));
        let calls = AcmCalls::default();
        let mut executor = certificate_executor(
            at_importing_certificate(),
            certificate_world_acm(world.clone(), calls.clone(), 0, false),
        )
        .await;

        executor.step().await.expect("records the token");
        executor.step().await.expect("imports its own certificate");
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(
            state.certificate_arn.as_deref(),
            Some(imported_certificate_arn(2).as_str())
        );
        assert_eq!(calls.imports.lock().unwrap().len(), 1);
    }

    /// The import response is lost, then the worker is torn down: the delete finds the
    /// certificate by its token and deletes it, after the function.
    #[tokio::test]
    async fn teardown_after_a_lost_certificate_import_deletes_the_certificate() {
        let world = CertificateWorld::default();
        let acm_calls = AcmCalls::default();
        let calls = Calls::default();
        let mut lambda = MockLambdaApi::new();
        let recorded = calls.clone();
        lambda
            .expect_delete_function()
            .withf(|name, _| name == "test-public-func")
            .times(1)
            .returning(move |_, _| {
                record(&recorded, "DeleteFunction");
                Ok(())
            });
        lambda
            .expect_get_function_configuration()
            .returning(|_, _| Err(not_found("Function")));
        let mut apigw = MockApiGatewayV2Api::new();
        apigw
            .expect_get_domain_name()
            .returning(|_| Err(access_denied()));
        apigw.expect_delete_domain_name().times(0);
        let mut executor = SingleControllerExecutor::builder()
            .resource(function_public_ingress())
            .controller(at_importing_certificate())
            .platform(Platform::Aws)
            .service_provider(provider(
                lambda,
                certificate_world_acm(world.clone(), acm_calls.clone(), 1, false),
                apigw,
            ))
            .domain_metadata(create_test_domain_metadata("public-func"))
            .build()
            .await
            .unwrap();

        executor.step().await.expect("records the token");
        executor.step().await.expect_err("the response is lost");
        assert_eq!(world.lock().unwrap().len(), 1, "ACM holds the certificate");

        executor.delete().unwrap();
        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Deleted);
        assert_eq!(*calls.lock().unwrap(), ["DeleteFunction"]);
        assert_eq!(
            *acm_calls.deletes.lock().unwrap(),
            [imported_certificate_arn(1)]
        );
        assert!(world.lock().unwrap().is_empty(), "no certificate is left");
    }

    /// The delete removes the recorded certificate and any other import under the same token
    /// (a second import after a lookup that missed the first), once each.
    #[tokio::test]
    async fn delete_removes_every_certificate_imported_under_the_token() {
        let tags = |token: &str| {
            vec![Tag {
                key: "CreateAttempt".to_string(),
                value: token.to_string(),
            }]
        };
        let world: CertificateWorld = Arc::new(Mutex::new(vec![
            (imported_certificate_arn(1), tags("token-1")),
            (imported_certificate_arn(2), tags("token-1")),
            (imported_certificate_arn(3), tags("another-worker")),
        ]));
        let calls = AcmCalls::default();
        let mut executor = certificate_executor(
            AwsWorkerController {
                state: AwsWorkerState::DeletingCertificate,
                certificate_arn: Some(imported_certificate_arn(2)),
                certificate_import_token: Some("token-1".to_string()),
                ..Default::default()
            },
            certificate_world_acm(world.clone(), calls.clone(), 0, false),
        )
        .await;

        executor.step().await.expect("deletes the certificates");
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.state, AwsWorkerState::DeletingLogGroup);
        assert_eq!(state.certificate_arn, None);
        assert_eq!(state.certificate_import_token, None);
        assert_eq!(
            *calls.deletes.lock().unwrap(),
            [imported_certificate_arn(2), imported_certificate_arn(1)]
        );
        assert_eq!(
            world
                .lock()
                .unwrap()
                .iter()
                .map(|(arn, _)| arn.clone())
                .collect::<Vec<_>>(),
            [imported_certificate_arn(3)]
        );
    }

    /// A role installed before ListCertificates was granted: the import goes ahead (tagged with
    /// the token, so a later delete can find it once setup grants the list), and the delete
    /// still removes the recorded certificate.
    #[tokio::test]
    async fn denied_certificate_list_still_imports_and_deletes_the_recorded_certificate() {
        let world = CertificateWorld::default();
        let calls = AcmCalls::default();
        let mut executor = certificate_executor(
            at_importing_certificate(),
            certificate_world_acm(world.clone(), calls.clone(), 0, true),
        )
        .await;
        executor.step().await.expect("records the token");
        executor
            .step()
            .await
            .expect("imports although the lookup is denied");
        let mut controller = executor
            .internal_state::<AwsWorkerController>()
            .unwrap()
            .clone();
        assert_eq!(
            controller.certificate_arn.as_deref(),
            Some(imported_certificate_arn(1).as_str())
        );

        controller.state = AwsWorkerState::DeletingCertificate;
        let mut deleting = certificate_executor(
            controller,
            certificate_world_acm(world.clone(), calls.clone(), 0, true),
        )
        .await;
        deleting
            .step()
            .await
            .expect("deletes the recorded certificate");
        assert_eq!(
            deleting
                .internal_state::<AwsWorkerController>()
                .unwrap()
                .state,
            AwsWorkerState::DeletingLogGroup
        );
        assert!(world.lock().unwrap().is_empty());
    }

    /// A checkpoint saved by the previous version at `ImportingCertificate` has no token: the
    /// controller records one before importing.
    #[tokio::test]
    async fn import_checkpoint_from_the_previous_version_records_a_token_first() {
        let mut value = serialize_controller(&at_importing_certificate()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("certificateImportToken")
            .expect("the field is serialized");
        let restored = crate::core::deserialize_controller(value).unwrap();
        let restored = restored
            .as_any()
            .downcast_ref::<AwsWorkerController>()
            .unwrap()
            .clone();
        assert_eq!(restored.certificate_import_token, None);

        let world = CertificateWorld::default();
        let calls = AcmCalls::default();
        let mut executor = certificate_executor(
            restored,
            certificate_world_acm(world.clone(), calls.clone(), 0, false),
        )
        .await;
        executor.step().await.expect("records the token");
        assert!(calls.imports.lock().unwrap().is_empty());
        executor.step().await.expect("imports the certificate");
        assert_eq!(calls.imports.lock().unwrap().len(), 1);
        assert_eq!(
            executor
                .internal_state::<AwsWorkerController>()
                .unwrap()
                .state,
            AwsWorkerState::CreatingApiGateway
        );
    }

    /// A renewed certificate is reimported into the same ARN without tags: ACM rejects tags on
    /// a reimport.
    #[tokio::test]
    async fn renewed_certificate_is_reimported_without_tags() {
        let mut acm = MockAcmApi::new();
        acm.expect_reimport_certificate()
            .withf(|request| {
                request.certificate_arn == imported_certificate_arn(1) && request.tags.is_none()
            })
            .times(1)
            .returning(|request| {
                Ok(ImportCertificateResponse {
                    certificate_arn: request.certificate_arn,
                })
            });
        let mut executor = certificate_executor(
            AwsWorkerController {
                state: AwsWorkerState::UpdateImportingCertificate,
                certificate_arn: Some(imported_certificate_arn(1)),
                certificate_issued_at: Some("2023-01-01T00:00:00Z".to_string()),
                ..Default::default()
            },
            acm,
        )
        .await;
        executor
            .step()
            .await
            .expect("reimports the renewed certificate");
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(state.state, AwsWorkerState::UpdateCodeStart);
        assert_eq!(
            state.certificate_issued_at.as_deref(),
            Some("2024-01-01T00:00:00Z")
        );
        executor.step().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Running);
        assert_eq!(
            executor
                .internal_state::<AwsWorkerController>()
                .unwrap()
                .state,
            AwsWorkerState::Ready
        );
    }

    /// Heartbeats must not replay the last deployment's code/config/trigger diff.
    #[rstest]
    #[case::never_updated(false, false, false)]
    #[case::previously_updated(true, false, false)]
    #[case::old_update_checkpoint(false, true, false)]
    #[case::pending_metadata(false, false, true)]
    #[tokio::test]
    async fn certificate_renewal_returns_to_ready_without_updating_worker(
        #[case] previously_updated: bool,
        #[case] old_checkpoint: bool,
        #[case] pending_metadata: bool,
    ) {
        let mut lambda = MockLambdaApi::new();
        lambda
            .expect_get_function_configuration()
            .returning(|name, _| Ok(create_successful_function_response(name)));
        // Every mutation is deliberately left without an expectation.
        let mut acm = MockAcmApi::new();
        acm.expect_reimport_certificate()
            .withf(|request| {
                request.certificate_arn == imported_certificate_arn(1)
                    && request.tags.is_none()
                    && request.certificate.contains("MIIBtest")
            })
            .times(if pending_metadata { 0 } else { 1 })
            .returning(|request| {
                Ok(ImportCertificateResponse {
                    certificate_arn: request.certificate_arn,
                })
            });
        let provider = setup_mock_service_provider(Arc::new(lambda), Some(Arc::new(acm)), None);
        let mut controller = AwsWorkerController {
            state: AwsWorkerState::Ready,
            certificate_arn: Some(imported_certificate_arn(1)),
            event_source_mappings: vec!["live-mapping-uuid".to_string()],
            certificate_issued_at: Some("2023-01-01T00:00:00Z".to_string()),
            ..at_importing_certificate()
        };
        if old_checkpoint {
            controller.state = AwsWorkerState::UpdateImportingCertificate;
        }
        let mut metadata = create_test_domain_metadata("public-func");
        if pending_metadata {
            let info = metadata.resources.get_mut("public-func").unwrap();
            info.issued_at = None;
            info.certificate_chain = None;
            info.private_key = None;
        }
        let mut completed = false;
        for _ in 0..10 {
            // Each step starts from the serialized checkpoint, as a fresh process would.
            let restored =
                crate::core::deserialize_controller(serialize_controller(&controller).unwrap())
                    .unwrap();
            let mut builder = SingleControllerExecutor::builder()
                .resource(function_public_ingress())
                .controller(
                    restored
                        .as_any()
                        .downcast_ref::<AwsWorkerController>()
                        .unwrap()
                        .clone(),
                )
                .platform(Platform::Aws)
                .service_provider(provider.clone())
                .domain_metadata(metadata.clone());
            if previously_updated {
                let mut previous = function_public_ingress();
                previous.code = alien_core::WorkerCode::Image {
                    image: "old-image:previous".to_string(),
                };
                previous.triggers = vec![alien_core::WorkerTrigger::Schedule {
                    cron: "0 * * * *".to_string(),
                }];
                builder = builder.previous_resource(previous);
            }
            let mut executor = builder.build().await.unwrap();
            let result = executor
                .step()
                .await
                .expect("certificate renewal must succeed");
            controller = executor
                .internal_state::<AwsWorkerController>()
                .unwrap()
                .clone();
            assert!(matches!(
                executor.status(),
                ResourceStatus::Running | ResourceStatus::Updating
            ));
            if controller.state == AwsWorkerState::Ready {
                assert_eq!(controller.event_source_mappings, vec!["live-mapping-uuid"]);
                assert_eq!(
                    controller.certificate_issued_at.as_deref(),
                    Some(if pending_metadata {
                        "2023-01-01T00:00:00Z"
                    } else {
                        "2024-01-01T00:00:00Z"
                    })
                );
                assert!(result.suggested_delay.is_some_and(|delay| !delay.is_zero()));
                completed = true;
                break;
            }
        }
        assert!(completed, "renewal must finish at Ready");
    }

    #[rstest]
    #[case::retry(false, 1, false)]
    #[case::delete(true, 1, false)]
    #[case::exhausted_retry_budget(false, 12, true)]
    #[tokio::test]
    async fn certificate_renewal_lost_response_recovers_or_deletes(
        #[case] delete: bool,
        #[case] failures: usize,
        #[case] retryable: bool,
    ) {
        let installed = Arc::new(Mutex::new(Vec::new()));
        let writes = installed.clone();
        let mut acm = MockAcmApi::new();
        acm.expect_reimport_certificate()
            .times(if delete { failures } else { failures + 1 })
            .returning(move |request| {
                assert_eq!(request.certificate_arn, imported_certificate_arn(1));
                let mut writes = writes.lock().unwrap();
                writes.push(request.certificate.clone());
                if writes.len() <= failures {
                    // ACM committed the write, but the caller received an error. Use a
                    // non-retryable error to exercise the terminal refresh recovery path.
                    let mut error = access_denied();
                    error.retryable = retryable;
                    return Err(error);
                }
                Ok(ImportCertificateResponse {
                    certificate_arn: request.certificate_arn,
                })
            });
        let deleted_certificate = Arc::new(Mutex::new(false));
        if delete {
            let deleted = deleted_certificate.clone();
            acm.expect_delete_certificate()
                .times(1)
                .returning(move |arn| {
                    assert_eq!(arn, imported_certificate_arn(1));
                    *deleted.lock().unwrap() = true;
                    Ok(())
                });
        }
        let deleted_function = Arc::new(Mutex::new(false));
        let read_deleted = deleted_function.clone();
        let mut lambda = MockLambdaApi::new();
        lambda
            .expect_get_function_configuration()
            .returning(move |name, _| {
                if *read_deleted.lock().unwrap() {
                    Err(not_found("Function"))
                } else {
                    Ok(create_successful_function_response(name))
                }
            });
        if delete {
            lambda
                .expect_delete_function()
                .times(1)
                .returning(move |name, _| {
                    assert_eq!(name, "test-public-func");
                    *deleted_function.lock().unwrap() = true;
                    Ok(())
                });
        }
        let mut logs = MockCloudWatchLogsApi::new();
        if delete {
            logs.expect_delete_log_group()
                .times(1)
                .returning(|_| Ok(()));
        }
        let provider = setup_mock_service_provider_with_logs(
            Arc::new(lambda),
            Some(Arc::new(acm)),
            None,
            Arc::new(logs),
        );
        let single = SingleControllerExecutor::builder()
            .resource(function_public_ingress())
            .controller(AwsWorkerController {
                state: AwsWorkerState::Ready,
                arn: Some(
                    "arn:aws:lambda:us-east-1:123456789012:function:test-public-func".to_string(),
                ),
                certificate_arn: Some(imported_certificate_arn(1)),
                certificate_issued_at: Some("2023-01-01T00:00:00Z".to_string()),
                log_retention_days: Some(alien_core::AWS_LOG_RETENTION_DAYS),
                ..Default::default()
            })
            .platform(Platform::Aws)
            .service_provider(provider.clone())
            .domain_metadata(create_test_domain_metadata("public-func"))
            .build()
            .await
            .unwrap();
        let (mut stack, client, config) = single.with_context(|ctx| {
            (
                ctx.desired_stack.clone(),
                ctx.client_config.clone(),
                ctx.deployment_config.clone(),
            )
        });
        let mut state = single.stack_state().clone();
        for (id, entry) in &mut stack.resources {
            if id != "public-func" {
                entry.lifecycle = ResourceLifecycle::Frozen;
            }
        }
        for (id, entry) in &mut state.resources {
            if id != "public-func" {
                entry.lifecycle = Some(ResourceLifecycle::Frozen);
            }
        }
        let executor = StackExecutor::builder(&stack, client)
            .deployment_config(&config)
            .service_provider(provider.clone())
            .lifecycle_filter(vec![ResourceLifecycle::Live])
            .step_out_of_scope_resources(false)
            .build()
            .unwrap();
        for attempt in 1..=failures {
            let result = executor.refresh(state).await.unwrap();
            assert_eq!(
                result.heartbeats.len(),
                1,
                "failed renewal must preserve health telemetry"
            );
            assert!(result.suggested_delay_ms.is_some_and(|delay| delay > 0));
            state =
                serde_json::from_slice(&serde_json::to_vec(&result.next_state).unwrap()).unwrap();
            let resource = &state.resources["public-func"];
            assert!(resource
                .error
                .as_ref()
                .unwrap()
                .message
                .contains("certificate"));
            if !retryable || attempt >= 10 {
                assert_eq!(resource.status, ResourceStatus::RefreshFailed);
                assert!(result.suggested_delay_ms.unwrap() >= 30_000);
            }
            let restored =
                crate::core::deserialize_controller(resource.internal_state.clone().unwrap())
                    .unwrap();
            assert_eq!(
                restored
                    .as_any()
                    .downcast_ref::<AwsWorkerController>()
                    .unwrap()
                    .certificate_issued_at
                    .as_deref(),
                Some("2023-01-01T00:00:00Z")
            );
        }
        let restored = crate::core::deserialize_controller(
            state.resources["public-func"]
                .internal_state
                .clone()
                .unwrap(),
        )
        .unwrap();
        if delete {
            let mut deleting = SingleControllerExecutor::builder()
                .resource(function_public_ingress())
                .controller(
                    restored
                        .as_any()
                        .downcast_ref::<AwsWorkerController>()
                        .unwrap()
                        .clone(),
                )
                .platform(Platform::Aws)
                .service_provider(provider)
                .build()
                .await
                .unwrap();
            deleting.delete().unwrap();
            deleting.run_until_terminal().await.unwrap();
            assert_eq!(deleting.status(), ResourceStatus::Deleted);
            assert!(*deleted_certificate.lock().unwrap());
        } else {
            let recovered = executor.refresh(state).await.unwrap();
            let resource = &recovered.next_state.resources["public-func"];
            assert_eq!(resource.status, ResourceStatus::Running);
            assert!(resource.error.is_none());
            assert!(recovered.suggested_delay_ms.is_some_and(|delay| delay > 0));
            let restored =
                crate::core::deserialize_controller(resource.internal_state.clone().unwrap())
                    .unwrap();
            assert_eq!(
                restored
                    .as_any()
                    .downcast_ref::<AwsWorkerController>()
                    .unwrap()
                    .certificate_issued_at
                    .as_deref(),
                Some("2024-01-01T00:00:00Z")
            );
            let writes = installed.lock().unwrap();
            assert_eq!(writes.len(), failures + 1);
            assert_eq!(writes[0], writes[1]);
        }
    }

    // ─────────────── LOG GROUP ────────────────

    /// The delete step for the function's log group, against `logs`.
    async fn log_group_executor(logs: MockCloudWatchLogsApi) -> SingleControllerExecutor {
        SingleControllerExecutor::builder()
            .resource(function_public_ingress())
            .controller(AwsWorkerController {
                state: AwsWorkerState::DeletingCertificate,
                ..Default::default()
            })
            .platform(Platform::Aws)
            .service_provider(setup_mock_service_provider_with_logs(
                Arc::new(MockLambdaApi::new()),
                None,
                None,
                Arc::new(logs),
            ))
            .build()
            .await
            .unwrap()
    }

    /// Teardown ends by deleting the log group `ensure_log_group` created, by its exact name.
    #[tokio::test]
    async fn teardown_deletes_the_function_log_group() {
        let mut logs = MockCloudWatchLogsApi::new();
        logs.expect_delete_log_group()
            .withf(|name| name == "/aws/lambda/test-public-func")
            .times(1)
            .returning(|_| Ok(()));
        let mut executor = log_group_executor(logs).await;

        executor
            .step()
            .await
            .expect("the certificate step continues");
        assert_eq!(
            executor
                .internal_state::<AwsWorkerController>()
                .unwrap()
                .state,
            AwsWorkerState::DeletingLogGroup
        );
        executor.run_until_terminal().await.expect("teardown runs");
        assert_eq!(executor.status(), ResourceStatus::Deleted);
    }

    /// A log group that is already gone, or that the role may not delete, does not stop the
    /// delete; any other error is returned and the step is retried.
    #[rstest]
    #[case::gone(not_found("LogGroup"), true)]
    #[case::denied(access_denied(), true)]
    #[case::unavailable(
        AlienError::new(CloudClientErrorData::RemoteServiceUnavailable {
            message: "unavailable".to_string(),
        }),
        false
    )]
    #[tokio::test]
    async fn log_group_delete_outcomes(
        #[case] error: AlienError<CloudClientErrorData>,
        #[case] finishes: bool,
    ) {
        let mut logs = MockCloudWatchLogsApi::new();
        logs.expect_delete_log_group()
            .times(1)
            .returning(move |_| Err(error.clone()));
        let mut executor = log_group_executor(logs).await;
        executor
            .step()
            .await
            .expect("the certificate step continues");

        let result = executor.step().await;
        let state = executor.internal_state::<AwsWorkerController>().unwrap();
        if finishes {
            result.expect("the delete finishes");
            assert_eq!(state.state, AwsWorkerState::Deleted);
        } else {
            result.expect_err("the error is returned");
            assert_eq!(state.state, AwsWorkerState::DeletingLogGroup);
        }
    }

    /// A linked sandbox can publish a new image version after this worker rendered its binding
    /// (a rebuild that becomes active later, a re-registration). The worker must pick it up
    /// without its own configuration changing, and must not touch Lambda when nothing moved.
    mod linked_binding_refresh {
        use super::*;
        use crate::sandbox::{AwsSandboxController, AwsSandboxState};
        use alien_core::{
            ResourceRef, Sandbox, SandboxCode, SandboxEgress, SandboxLifecyclePolicy,
        };

        const IMAGE_ARN: &str = "arn:aws:lambda:us-east-1:123456789012:microvm-image:test-sb";

        fn sandbox() -> Sandbox {
            Sandbox::new("sb".to_string())
                .code(SandboxCode::Image {
                    image: "registry.example.com/sb:1".to_string(),
                    bundled_from: None,
                })
                .egress(SandboxEgress::None)
                .lifecycle(SandboxLifecyclePolicy {
                    max_lifetime_seconds: Some(1800),
                    idle_pause_seconds: None,
                    ..Default::default()
                })
                .build()
        }

        fn sandbox_on(version: &str, state: AwsSandboxState) -> AwsSandboxController {
            AwsSandboxController {
                state,
                image_identifier: Some(IMAGE_ARN.to_string()),
                image_arn: Some(IMAGE_ARN.to_string()),
                active_version: Some(version.to_string()),
                region: Some("us-east-1".to_string()),
                ..Default::default()
            }
        }

        fn linked_worker() -> Worker {
            let mut worker = basic_function();
            worker.links = vec![ResourceRef::new(Sandbox::RESOURCE_TYPE, "sb")];
            worker
        }

        /// The sandbox binding variable as a worker renders it for `version`.
        fn binding_variable(version: &str) -> (String, String) {
            let params = sandbox_on(version, AwsSandboxState::Ready)
                .get_binding_params()
                .unwrap()
                .expect("a ready sandbox publishes a binding");
            alien_core::bindings::serialize_binding_as_env_var("sb", &params)
                .unwrap()
                .into_iter()
                .next()
                .unwrap()
        }

        async fn executor(
            lambda: MockLambdaApi,
            controller: AwsWorkerController,
            sandbox_controller: AwsSandboxController,
            previous: Option<Worker>,
        ) -> SingleControllerExecutor {
            super::FORCED_BINDING_CHECK.with(|forced| forced.set(true));
            let provider = setup_mock_service_provider(Arc::new(lambda), None, None);
            let mut builder = SingleControllerExecutor::builder()
                .resource(linked_worker())
                .controller(controller)
                .platform(Platform::Aws)
                .service_provider(provider)
                .with_test_dependencies()
                .with_dependency(
                    Network::new("default-network".into())
                        .settings(NetworkSettings::UseDefault)
                        .build(),
                    AwsNetworkController::mock_ready("vpc-test", 0),
                )
                .with_dependency(sandbox(), sandbox_controller);
            if let Some(previous) = previous {
                builder = builder.previous_resource(previous);
            }
            builder.build().await.unwrap()
        }

        fn active(lambda: &mut MockLambdaApi) {
            lambda
                .expect_get_function_configuration()
                .returning(|name, _| Ok(create_successful_function_response(name)));
        }

        /// The full environment the worker applies when the sandbox serves `version`, as Lambda
        /// would then hold it.
        async fn rendered_environment(version: &str) -> HashMap<String, String> {
            let captured = Arc::new(std::sync::Mutex::new(None));
            let sink = captured.clone();
            let mut lambda = MockLambdaApi::new();
            active(&mut lambda);
            lambda
                .expect_get_function_environment()
                .returning(|_| Ok(HashMap::new()));
            lambda
                .expect_update_function_configuration()
                .returning(move |name, request| {
                    *sink.lock().unwrap() = request
                        .environment
                        .and_then(|environment| environment.variables);
                    Ok(create_successful_function_response(name))
                });
            let mut executor = executor(
                lambda,
                AwsWorkerController::mock_ready("basic-func"),
                sandbox_on(version, AwsSandboxState::Ready),
                None,
            )
            .await;
            executor.step().await.unwrap();
            executor.step().await.unwrap();
            let rendered = captured.lock().unwrap().clone();
            rendered.expect("the worker applies its environment")
        }

        /// The worker as the stack mutations prepare it, with its previous release's code, so an
        /// update sees only a code change.
        async fn previous_release() -> Worker {
            let mut lambda = MockLambdaApi::new();
            active(&mut lambda);
            let mut executor = executor(
                lambda,
                AwsWorkerController::mock_ready("basic-func"),
                sandbox_on("1.0", AwsSandboxState::Ready),
                None,
            )
            .await;
            let mut previous = executor
                .desired_resource_config_mut("basic-func")
                .and_then(|config| config.downcast_ref::<Worker>().cloned())
                .expect("the prepared worker");
            previous.code = alien_core::WorkerCode::Image {
                image: "registry.example.com/worker:old".into(),
            };
            previous
        }

        fn carries(variables: Option<&HashMap<String, String>>, version: &str) -> bool {
            let (name, value) = binding_variable(version);
            variables
                .and_then(|variables| variables.get(&name))
                .is_some_and(|live| {
                    serde_json::from_str::<serde_json::Value>(live).unwrap()
                        == serde_json::from_str::<serde_json::Value>(&value).unwrap()
                })
        }

        /// State saved before the replaced-version fields existed still loads, with none.
        #[test]
        fn state_without_replaced_sandbox_versions_loads() {
            let mut value =
                serde_json::to_value(AwsWorkerController::mock_ready("basic-func")).unwrap();
            let object = value.as_object_mut().unwrap();
            object.insert("sent_sandbox_versions".into(), serde_json::json!({}));
            object.remove("replacedSandboxVersions");
            object.remove("replaced_sandbox_versions");
            let loaded: AwsWorkerController = serde_json::from_value(value).unwrap();
            assert!(loaded.replaced_sandbox_versions.is_empty());
        }

        /// A worker whose state has no record of its binding (saved before the tracking, or
        /// imported) still protects the version a refresh takes out: it is read from the live
        /// function. The window starts when the function is Active again, not when the write
        /// was built or sent.
        #[tokio::test]
        async fn a_binding_refresh_protects_the_live_version_from_the_moment_it_settles() {
            let mut lambda = MockLambdaApi::new();
            active(&mut lambda);
            let live = rendered_environment("1.0").await;
            lambda
                .expect_get_function_environment()
                .returning(move |_| Ok(live.clone()));
            lambda
                .expect_update_function_configuration()
                .returning(|name, _| Ok(create_successful_function_response(name)));
            let mut executor = executor(
                lambda,
                AwsWorkerController::mock_ready("basic-func"),
                sandbox_on("2.0", AwsSandboxState::Ready),
                None,
            )
            .await;
            // The heartbeat, then the write.
            executor.step().await.unwrap();
            executor.step().await.unwrap();
            let state = executor.internal_state::<AwsWorkerController>().unwrap();
            assert_eq!(state.replaced_sandbox_versions.len(), 1);
            assert_eq!(state.replaced_sandbox_versions[0].version, "1.0");
            assert_eq!(
                state.replaced_sandbox_versions[0].replaced_at, None,
                "the write is not applied yet: protected, window not started"
            );
            executor.step().await.unwrap();
            let state = executor.internal_state::<AwsWorkerController>().unwrap();
            assert!(state.replaced_sandbox_versions[0].replaced_at.is_some());
        }

        /// A write that lands but errors (a timeout, or a later write of the same update failing)
        /// must not lose the protection: the retry reads the live environment, which already
        /// carries 2.0, so only the entry recorded before the write still protects 1.0.
        #[tokio::test]
        async fn a_write_that_lands_and_errors_still_protects_the_old_version() {
            let mut lambda = MockLambdaApi::new();
            active(&mut lambda);
            let old = rendered_environment("1.0").await;
            let new = rendered_environment("2.0").await;
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = reads.clone();
            lambda
                .expect_get_function_environment()
                .returning(move |_| {
                    // The first read sees 1.0; once the write has "landed" the function carries 2.0.
                    if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                        Ok(old.clone())
                    } else {
                        Ok(new.clone())
                    }
                });
            let writes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let write_counter = writes.clone();
            lambda
                .expect_update_function_configuration()
                .returning(move |name, _| {
                    if write_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        // Lands on the function, but the response is lost.
                        Err(AlienError::new(
                            alien_client_core::ErrorData::RemoteResourceConflict {
                                message: "timed out".to_string(),
                                resource_type: "lambda".to_string(),
                                resource_name: "basic-func".to_string(),
                            },
                        ))
                    } else {
                        Ok(create_successful_function_response(name))
                    }
                });
            let mut executor = executor(
                lambda,
                AwsWorkerController::mock_ready("basic-func"),
                sandbox_on("2.0", AwsSandboxState::Ready),
                None,
            )
            .await;
            // Heartbeat, the write that errors, then the retry until the write is applied.
            for _ in 0..6 {
                let _ = executor.step().await;
                if writes.load(std::sync::atomic::Ordering::SeqCst) >= 2 {
                    break;
                }
            }
            let state = executor.internal_state::<AwsWorkerController>().unwrap();
            assert!(
                state
                    .replaced_sandbox_versions
                    .iter()
                    .any(|r| r.version == "1.0"),
                "1.0 must stay protected after the write that errored: {:?}",
                state.replaced_sandbox_versions
            );
        }

        /// The staging case: the sandbox moved from 1.0 to 2.0 and the worker was never updated.
        /// The heartbeat sees the difference and applies the current binding, once.
        #[tokio::test]
        async fn a_heartbeat_applies_a_linked_binding_that_moved() {
            let mut lambda = MockLambdaApi::new();
            active(&mut lambda);
            let live = rendered_environment("1.0").await;
            assert!(carries(Some(&live), "1.0"));
            lambda
                .expect_get_function_environment()
                .times(2)
                .returning(move |_| Ok(live.clone()));
            lambda
                .expect_update_function_configuration()
                .times(1)
                .withf(|_, request| {
                    carries(
                        request
                            .environment
                            .as_ref()
                            .and_then(|environment| environment.variables.as_ref()),
                        "2.0",
                    ) && request.memory_size.is_none()
                        && request.role.is_none()
                })
                .returning(|name, _| Ok(create_successful_function_response(name)));
            let worker = AwsWorkerController::mock_ready("basic-func");
            let own_binding = worker.get_binding_params().unwrap();
            let mut executor = executor(
                lambda,
                worker,
                sandbox_on("2.0", AwsSandboxState::Ready),
                None,
            )
            .await;

            executor.step().await.expect("the heartbeat runs");
            assert_eq!(
                executor
                    .internal_state::<AwsWorkerController>()
                    .unwrap()
                    .state,
                AwsWorkerState::RefreshingLinkedBindings
            );
            assert_eq!(
                executor.status(),
                ResourceStatus::Updating,
                "the planner must not start an update mid-refresh: updates begin only from Ready"
            );
            executor
                .step()
                .await
                .expect("the refresh applies the binding");
            executor.step().await.expect("the refresh settles");
            let controller = executor.internal_state::<AwsWorkerController>().unwrap();
            assert_eq!(controller.state, AwsWorkerState::Ready);
            assert_eq!(
                controller.get_binding_params().unwrap(),
                own_binding,
                "a refresh must not change the worker's own binding, or its dependents would follow"
            );
        }

        /// No fleet churn: a live environment that already matches, even with the JSON keys in
        /// another order, makes no write.
        #[tokio::test]
        async fn a_heartbeat_leaves_matching_bindings_alone() {
            let current = rendered_environment("2.0").await;
            let (name, _) = binding_variable("2.0");
            let mut reformatted = current.clone();
            let pretty = serde_json::to_string_pretty(
                &serde_json::from_str::<serde_json::Value>(&current[&name]).unwrap(),
            )
            .unwrap();
            reformatted.insert(name.clone(), pretty);
            for live in [current, reformatted] {
                let mut lambda = MockLambdaApi::new();
                active(&mut lambda);
                lambda
                    .expect_get_function_environment()
                    .times(1)
                    .returning(move |_| Ok(live.clone()));
                lambda.expect_update_function_configuration().times(0);
                let mut executor = executor(
                    lambda,
                    AwsWorkerController::mock_ready("basic-func"),
                    sandbox_on("2.0", AwsSandboxState::Ready),
                    None,
                )
                .await;
                executor.step().await.expect("the heartbeat runs");
                assert_eq!(
                    executor
                        .internal_state::<AwsWorkerController>()
                        .unwrap()
                        .state,
                    AwsWorkerState::Ready
                );
            }
        }

        /// Every worker compares once in any eleven consecutive heartbeats, at the 30-second
        /// heartbeat, the manager's 60-second tick and a 90-second one alike, so a heartbeat that
        /// keeps landing in one half-minute still reaches its slot.
        #[test]
        fn each_worker_compares_once_in_eleven_heartbeats_at_any_interval() {
            let start = chrono::DateTime::from_timestamp(1_800_000_007, 0).unwrap();
            for interval in [30, 60, 90] {
                for name in ["test-a", "test-b", "stack-worker", "w"] {
                    for shift in [0, 11, 29] {
                        let due = (0..super::super::LINKED_BINDING_CHECK_SLOTS)
                            .filter(|beat| {
                                super::super::binding_window_open(
                                    name,
                                    start + chrono::Duration::seconds(shift + beat * interval),
                                )
                            })
                            .count();
                        assert_eq!(due, 1, "{name} every {interval}s, shifted {shift}s");
                    }
                }
            }
        }

        /// A throttled read skips the comparison: the heartbeat still succeeds, the worker stays
        /// Ready and healthy, and nothing is written.
        #[tokio::test]
        async fn a_throttled_comparison_is_skipped_without_failing_the_heartbeat() {
            let mut lambda = MockLambdaApi::new();
            active(&mut lambda);
            lambda
                .expect_get_function_environment()
                .times(1)
                .returning(|_| {
                    Err(AlienError::new(CloudClientErrorData::RateLimitExceeded {
                        message: "Rate exceeded".to_string(),
                    }))
                });
            lambda.expect_update_function_configuration().times(0);
            let mut executor = executor(
                lambda,
                AwsWorkerController::mock_ready("basic-func"),
                sandbox_on("2.0", AwsSandboxState::Ready),
                None,
            )
            .await;
            executor
                .step()
                .await
                .expect("a throttled comparison does not fail the heartbeat");
            assert_eq!(
                executor
                    .internal_state::<AwsWorkerController>()
                    .unwrap()
                    .state,
                AwsWorkerState::Ready
            );
            assert_eq!(executor.status(), ResourceStatus::Running);
        }

        /// No new write per heartbeat: a heartbeat that finds no drift leaves the controller's
        /// state exactly as it was, so the deployment loop has nothing new to persist.
        #[tokio::test]
        async fn a_heartbeat_without_drift_changes_no_state() {
            let current = rendered_environment("2.0").await;
            let mut lambda = MockLambdaApi::new();
            active(&mut lambda);
            lambda
                .expect_get_function_environment()
                .times(1)
                .returning(move |_| Ok(current.clone()));
            lambda.expect_update_function_configuration().times(0);
            let before = AwsWorkerController::mock_ready("basic-func");
            let mut executor = executor(
                lambda,
                before.clone(),
                sandbox_on("2.0", AwsSandboxState::Ready),
                None,
            )
            .await;
            executor.step().await.expect("the heartbeat runs");
            assert_eq!(
                serialize_controller(executor.internal_state::<AwsWorkerController>().unwrap())
                    .unwrap(),
                serialize_controller(&before).unwrap()
            );
        }

        /// Ordering: while the sandbox is in its own update it has not reached the value its
        /// dependents should see, so the worker neither compares nor writes.
        #[tokio::test]
        async fn a_heartbeat_waits_for_a_linked_resource_in_its_own_flow() {
            let mut lambda = MockLambdaApi::new();
            active(&mut lambda);
            lambda.expect_get_function_environment().times(0);
            lambda.expect_update_function_configuration().times(0);
            let mut executor = executor(
                lambda,
                AwsWorkerController::mock_ready("basic-func"),
                sandbox_on("1.0", AwsSandboxState::WaitingForRolledImageActive),
                None,
            )
            .await;
            executor.step().await.expect("the heartbeat runs");
            assert_eq!(
                executor
                    .internal_state::<AwsWorkerController>()
                    .unwrap()
                    .state,
                AwsWorkerState::Ready
            );
        }

        /// The other staging case: the worker's code changed in the same release, so it was
        /// updated, but its own configuration did not change and the update skipped the
        /// environment. It must re-render the binding the sandbox publishes now.
        #[tokio::test]
        async fn a_code_only_update_applies_a_linked_binding_that_moved() {
            let mut lambda = MockLambdaApi::new();
            active(&mut lambda);
            let live = rendered_environment("1.0").await;
            lambda
                .expect_get_function_environment()
                .times(2)
                .returning(move |_| Ok(live.clone()));
            lambda
                .expect_update_function_configuration()
                .times(1)
                .withf(|_, request| {
                    carries(
                        request
                            .environment
                            .as_ref()
                            .and_then(|environment| environment.variables.as_ref()),
                        "2.0",
                    )
                })
                .returning(|name, _| Ok(create_successful_function_response(name)));
            let previous = previous_release().await;
            let controller = AwsWorkerController {
                state: AwsWorkerState::UpdateConfigStart,
                ..AwsWorkerController::mock_ready("basic-func")
            };
            let mut executor = executor(
                lambda,
                controller,
                sandbox_on("2.0", AwsSandboxState::Ready),
                Some(previous),
            )
            .await;
            executor
                .step()
                .await
                .expect("the update re-renders the binding");
            assert_eq!(
                executor
                    .internal_state::<AwsWorkerController>()
                    .unwrap()
                    .state,
                AwsWorkerState::UpdateConfigWaitForActive
            );
        }

        /// A code-only update whose bindings did not move still makes no configuration write.
        #[tokio::test]
        async fn a_code_only_update_with_current_bindings_writes_nothing() {
            let mut lambda = MockLambdaApi::new();
            active(&mut lambda);
            let live = rendered_environment("2.0").await;
            lambda
                .expect_get_function_environment()
                .times(1)
                .returning(move |_| Ok(live.clone()));
            lambda.expect_update_function_configuration().times(0);
            let previous = previous_release().await;
            let mut executor = executor(
                lambda,
                AwsWorkerController {
                    state: AwsWorkerState::UpdateConfigStart,
                    ..AwsWorkerController::mock_ready("basic-func")
                },
                sandbox_on("2.0", AwsSandboxState::Ready),
                Some(previous),
            )
            .await;
            executor.step().await.expect("the update runs");
            assert_eq!(
                executor
                    .internal_state::<AwsWorkerController>()
                    .unwrap()
                    .state,
                AwsWorkerState::UpdateConfigWaitForActive
            );
        }
    }

    /// Workers created by earlier code keep the log group they have. Ready gives it the
    /// retention period once, and a role without the grant leaves a visible warning instead
    /// of failing the worker.
    mod log_retention_reconcile {
        use super::*;
        use alien_core::{
            HeartbeatCollectionIssue, HeartbeatCollectionIssueReason, HeartbeatIssueSeverity,
            ResourceHeartbeatData, WorkerHeartbeatData,
        };
        use std::sync::atomic::{AtomicBool, Ordering};

        const LOG_GROUP: &str = "/aws/lambda/test-basic-func";

        /// A Ready controller as the previous version saved it, before it recorded the
        /// retention it set.
        fn saved_by_previous_version() -> AwsWorkerController {
            let mut value =
                serde_json::to_value(AwsWorkerController::mock_ready("basic-func")).unwrap();
            let object = value.as_object_mut().unwrap();
            object.remove("logRetentionDays");
            object.remove("logGroupDenial");
            serde_json::from_value(value).unwrap()
        }

        /// CloudWatch Logs where the group exists already, as Lambda or earlier code made it.
        /// Retention calls are recorded and succeed only while `granted` is set.
        fn existing_group(calls: Calls, granted: Arc<AtomicBool>) -> MockCloudWatchLogsApi {
            let mut logs = MockCloudWatchLogsApi::new();
            let recorded = calls.clone();
            logs.expect_create_log_group().returning(move |request| {
                record(
                    &recorded,
                    &format!("CreateLogGroup {}", request.log_group_name),
                );
                Err(AlienError::new(
                    CloudClientErrorData::RemoteResourceConflict {
                        resource_type: "CloudWatch Logs log group".to_string(),
                        resource_name: request.log_group_name,
                        message: "The specified log group already exists".to_string(),
                    },
                ))
            });
            logs.expect_put_retention_policy()
                .returning(move |request| {
                    record(
                        &calls,
                        &format!(
                            "PutRetentionPolicy {} {}",
                            request.log_group_name, request.retention_in_days
                        ),
                    );
                    if granted.load(Ordering::SeqCst) {
                        Ok(())
                    } else {
                        retention_denied(request.log_group_name)
                    }
                });
            logs
        }

        async fn ready_executor(logs: MockCloudWatchLogsApi) -> SingleControllerExecutor {
            let mut lambda = MockLambdaApi::new();
            lambda
                .expect_get_function_configuration()
                .returning(|name, _| Ok(create_successful_function_response(name)));
            SingleControllerExecutor::builder()
                .resource(basic_function())
                .controller(saved_by_previous_version())
                .platform(Platform::Aws)
                .service_provider(setup_mock_service_provider_with_logs(
                    Arc::new(lambda),
                    None,
                    None,
                    Arc::new(logs),
                ))
                .with_test_dependencies()
                .build()
                .await
                .unwrap()
        }

        fn collection_issues(executor: &SingleControllerExecutor) -> Vec<HeartbeatCollectionIssue> {
            let [heartbeat] = executor.last_heartbeats() else {
                panic!("one heartbeat per step: {:?}", executor.last_heartbeats());
            };
            match &heartbeat.data {
                ResourceHeartbeatData::Worker(WorkerHeartbeatData::AwsLambda(data)) => {
                    data.status.collection_issues.clone()
                }
                other => panic!("unexpected heartbeat data {other:?}"),
            }
        }

        #[tokio::test]
        async fn a_heartbeat_sets_365_days_on_a_group_from_earlier_code_once() {
            super::FORCED_LOG_RETENTION_RETRY.with(|forced| forced.set(false));
            let calls = Calls::default();
            let granted = Arc::new(AtomicBool::new(true));
            let mut executor = ready_executor(existing_group(calls.clone(), granted)).await;

            executor.step().await.expect("the heartbeat runs");
            executor.step().await.expect("the next heartbeat runs");

            assert_eq!(executor.status(), ResourceStatus::Running);
            assert_eq!(
                *calls.lock().unwrap(),
                vec![
                    format!("CreateLogGroup {LOG_GROUP}"),
                    format!("PutRetentionPolicy {LOG_GROUP} 365"),
                ],
                "set once, not on every heartbeat"
            );
            assert_eq!(collection_issues(&executor), vec![]);
        }

        /// The heartbeat warning for a denial: the denied action and what AWS said.
        fn retention_warning(denial: &str) -> HeartbeatCollectionIssue {
            HeartbeatCollectionIssue {
                source: "log-retention".to_string(),
                reason: HeartbeatCollectionIssueReason::Forbidden,
                severity: HeartbeatIssueSeverity::Warning,
                message: format!(
                    "The management role cannot set the retention of log group '{LOG_GROUP}', \
                     so its logs are not kept for 365 days. Run a setup update to grant it. \
                     {denial}"
                ),
            }
        }

        /// A role from before the worker log group grant cannot create the group either; the
        /// worker keeps running and the warning names that action.
        #[tokio::test]
        async fn a_role_without_create_log_group_warns_and_keeps_running() {
            super::FORCED_LOG_RETENTION_RETRY.with(|forced| forced.set(false));
            let mut logs = MockCloudWatchLogsApi::new();
            logs.expect_create_log_group()
                .returning(|request| create_log_group_denied(request.log_group_name));
            let mut executor = ready_executor(logs).await;

            executor
                .step()
                .await
                .expect("a denial does not fail the heartbeat");

            assert_eq!(executor.status(), ResourceStatus::Running);
            assert_eq!(
                collection_issues(&executor),
                vec![retention_warning(&logs_access_denied::denial(
                    "CreateLogGroup",
                    LOG_GROUP
                ))]
            );
        }

        /// Only a denial is a warning: any other failure fails the heartbeat with its cause.
        #[tokio::test]
        async fn a_throttled_retention_call_fails_the_heartbeat() {
            super::FORCED_LOG_RETENTION_RETRY.with(|forced| forced.set(false));
            let mut logs = MockCloudWatchLogsApi::new();
            logs.expect_create_log_group().returning(|_| Ok(()));
            logs.expect_put_retention_policy()
                .returning(|_| Err(logs_access_denied::throttled()));
            let mut executor = ready_executor(logs).await;

            let error = executor
                .step()
                .await
                .expect_err("the throttled call fails the heartbeat");

            assert_eq!(error.code, "CLOUD_PLATFORM_ERROR");
            assert!(
                error
                    .message
                    .contains("Failed to set the worker log group's retention"),
                "{error:?}"
            );
            let set = error.source.as_deref().expect("the retention call's error");
            assert!(
                set.message
                    .contains("Failed to set the retention of log group"),
                "{error:?}"
            );
            assert_eq!(
                set.source.as_deref().map(|cause| cause.code.as_str()),
                Some("RATE_LIMIT_EXCEEDED")
            );
        }

        #[tokio::test]
        async fn a_role_without_the_grant_warns_until_a_setup_update_grants_it() {
            super::FORCED_LOG_RETENTION_RETRY.with(|forced| forced.set(false));
            let calls = Calls::default();
            let granted = Arc::new(AtomicBool::new(false));
            let mut executor = ready_executor(existing_group(calls.clone(), granted.clone())).await;

            executor
                .step()
                .await
                .expect("a denial does not fail the heartbeat");
            assert_eq!(executor.status(), ResourceStatus::Running);
            assert_eq!(
                collection_issues(&executor),
                vec![retention_warning(&logs_access_denied::denial(
                    "PutRetentionPolicy",
                    LOG_GROUP
                ))]
            );

            // Outside the retry window the warning stays and nothing is called again.
            executor.step().await.unwrap();
            assert_eq!(collection_issues(&executor).len(), 1);
            assert_eq!(calls.lock().unwrap().len(), 2);

            // A setup update grants the action; the next window sets the retention.
            granted.store(true, Ordering::SeqCst);
            super::FORCED_LOG_RETENTION_RETRY.with(|forced| forced.set(true));
            executor.step().await.unwrap();
            assert_eq!(executor.status(), ResourceStatus::Running);
            assert_eq!(collection_issues(&executor), vec![]);
            assert_eq!(
                calls.lock().unwrap()[2..],
                [
                    format!("CreateLogGroup {LOG_GROUP}"),
                    format!("PutRetentionPolicy {LOG_GROUP} 365"),
                ]
            );
        }
    }

    // ─────────────── PROTECTED INSTALL TESTS ───────────────────────

    const PROTECTED_WORKER: &str = "api";
    const PROTECTED_WORKER_NAME: &str = "test-api";

    fn pinned_image(digest_byte: char) -> String {
        format!(
            "123456789012.dkr.ecr.us-east-1.amazonaws.com/api@sha256:{}",
            digest_byte.to_string().repeat(64)
        )
    }

    fn pinned_worker(digest_byte: char, memory_mb: u32) -> Worker {
        Worker::new(PROTECTED_WORKER.to_string())
            .code(WorkerCode::Image {
                image: pinned_image(digest_byte),
            })
            .permissions("default-profile".to_string())
            .memory_mb(memory_mb)
            .build()
    }

    fn protected_settings() -> StackSettings {
        StackSettings {
            signing: Some(StackSigning {
                fingerprint: crate::core::verifier_test_support::settings("test").fingerprint,
                channel: CHANNEL.to_string(),
            }),
            ..Default::default()
        }
    }

    /// Steps `controller` once, as a worker with a public endpoint, on a protected install or
    /// not, and returns what it recorded.
    async fn step_public_worker(
        controller: AwsWorkerController,
        protected: bool,
        provider: Arc<MockPlatformServiceProvider>,
    ) -> AwsWorkerController {
        let mut executor = SingleControllerExecutor::builder()
            .resource(function_public_ingress())
            .controller(controller)
            .platform(Platform::Aws)
            .service_provider(provider)
            .stack_settings(if protected {
                protected_settings()
            } else {
                StackSettings::default()
            })
            .build()
            .await
            .unwrap();
        executor.step().await.expect("the step succeeds");
        executor
            .internal_state::<AwsWorkerController>()
            .unwrap()
            .clone()
    }

    /// The gateway address a worker shows: on an unprotected install the API's default endpoint,
    /// on a protected one none, because the verifier can't tell the install's API from one the
    /// control plane made, and an address it can't check isn't passed on.
    #[rstest]
    #[case::http_api(false, "https://abc123.execute-api.us-east-1.amazonaws.com")]
    #[case::rest_api(true, "https://abc123.execute-api.us-east-1.amazonaws.com/prod")]
    #[tokio::test]
    async fn a_protected_worker_shows_no_gateway_address(
        #[case] rest: bool,
        #[case] gateway: &str,
    ) {
        let controller = if rest {
            AwsWorkerController {
                state: AwsWorkerState::CreatingRestDeployment,
                rest_api_id: Some("abc123".to_string()),
                rest_deployment_id: Some("dep-1".to_string()),
                stage_name: Some("prod".to_string()),
                ..Default::default()
            }
        } else {
            AwsWorkerController {
                state: AwsWorkerState::CreatingApiStage,
                api_id: Some("abc123".to_string()),
                stage_name: Some("$default".to_string()),
                ..Default::default()
            }
        };
        let provider = || {
            if rest {
                let mut provider = MockPlatformServiceProvider::new();
                let mut rest_api = MockApiGatewayApi::new();
                rest_api.expect_tag_resource().returning(|_, _| Ok(()));
                let rest_api = Arc::new(rest_api);
                provider
                    .expect_get_aws_apigateway_client()
                    .returning(move |_| Ok(rest_api.clone()));
                Arc::new(provider)
            } else {
                setup_mock_service_provider(Arc::new(MockLambdaApi::new()), None, None)
            }
        };
        let unprotected = step_public_worker(controller.clone(), false, provider()).await;
        assert_eq!(unprotected.url.as_deref(), Some(gateway));
        let protected = step_public_worker(controller, true, provider()).await;
        assert_eq!(protected.url, None);
    }

    /// Lambda on a protected install: reads succeed, and invoking the verifier records the
    /// request and answers with `answer` (see [`answer_to`]). No write has an expectation, so a
    /// write fails the test.
    fn protected_lambda(
        invocations: Arc<Mutex<Vec<(String, Vec<u8>)>>>,
        answer: InvokeResponse,
    ) -> Arc<MockLambdaApi> {
        let mut lambda = MockLambdaApi::new();
        lambda
            .expect_get_function_environment()
            .returning(|_| Ok(HashMap::new()));
        lambda
            .expect_get_function_configuration()
            .returning(|_, _| Ok(create_successful_function_response(PROTECTED_WORKER_NAME)));
        lambda.expect_invoke().returning(move |request| {
            let read: serde_json::Value = serde_json::from_slice(&request.payload).unwrap();
            if read.get("readDeployerInputs").is_some() {
                // The install's store holds no input value; not a write, so not recorded.
                return Ok(invoke_answer(None, serde_json::json!({"inputs": {}})));
            }
            invocations
                .lock()
                .unwrap()
                .push((request.function_name.clone(), request.payload.clone()));
            Ok(answer_to(&answer, &request.payload))
        });
        Arc::new(lambda)
    }

    /// `answer` to the `applyWrite` in `payload`: a refusal as it is; a written answer
    /// (see [`written`]) with its one `answer` given for each of the request's writes.
    fn answer_to(answer: &InvokeResponse, payload: &[u8]) -> InvokeResponse {
        if answer.function_error.is_some() {
            return answer.clone();
        }
        let request: serde_json::Value = serde_json::from_slice(payload).unwrap();
        let writes = request["applyWrite"]["writes"]
            .as_array()
            .or_else(|| request["applyResourceWrite"]["writes"].as_array())
            .unwrap()
            .len();
        let mut body: serde_json::Value = serde_json::from_slice(&answer.payload).unwrap();
        let one = body.as_object_mut().unwrap().remove("answer").unwrap();
        body["answers"] = serde_json::json!(vec![one; writes]);
        InvokeResponse {
            payload: serde_json::to_vec(&body).unwrap(),
            ..answer.clone()
        }
    }

    fn invoke_answer(function_error: Option<&str>, payload: serde_json::Value) -> InvokeResponse {
        InvokeResponse {
            status_code: 200,
            function_error: function_error.map(str::to_string),
            log_result: None,
            payload: serde_json::to_vec(&payload).unwrap(),
            executed_version: None,
        }
    }

    async fn protected_update(
        answer: InvokeResponse,
    ) -> (
        SingleControllerExecutor,
        Result<(), AlienError<crate::error::ErrorData>>,
        Vec<(String, Vec<u8>)>,
        alien_core::ReleaseStatements,
    ) {
        let to = pinned_worker('2', 512);
        protected_update_to(to.clone(), to, None, answer).await
    }

    /// The protected worker updated to the signed `authored` worker, which the deployment
    /// hands the controller as `deployed`, with the signed `config`.
    async fn protected_update_to(
        authored: Worker,
        deployed: Worker,
        config: Option<alien_core::SignedStatement>,
        answer: InvokeResponse,
    ) -> (
        SingleControllerExecutor,
        Result<(), AlienError<crate::error::ErrorData>>,
        Vec<(String, Vec<u8>)>,
        alien_core::ReleaseStatements,
    ) {
        let from = pinned_worker('1', 256);
        let release = signed_release(
            Platform::Aws,
            &Stack::new("test".to_string())
                .add(authored, ResourceLifecycle::Live)
                .build(),
            2,
        );
        let invocations = Arc::new(Mutex::new(Vec::new()));
        let mut executor = SingleControllerExecutor::builder()
            .resource(from)
            .controller(AwsWorkerController {
                // A private worker has no address; the fixture's function URL is not one Lambda gives it.
                url: None,
                ..AwsWorkerController::mock_ready(PROTECTED_WORKER_NAME)
            })
            .platform(Platform::Aws)
            .service_provider(setup_mock_service_provider(
                protected_lambda(invocations.clone(), answer),
                None,
                None,
            ))
            .with_test_dependencies()
            .with_dependency(setup_role(), setup_role_controller())
            .with_dependency(setup_vault(), setup_vault_controller())
            .stack_settings(protected_settings())
            .signed_release(release.clone(), config)
            .build()
            .await
            .unwrap();
        executor.update(deployed).unwrap();
        let result = executor.run_until_terminal().await;
        let invocations = invocations.lock().unwrap().clone();
        (executor, result, invocations, release)
    }

    /// Env the deployment holds beside the signed release (set in the dashboard before the
    /// install was protected) never reaches a protected worker: the controller builds its env
    /// from what the release signs, and the verifier's tables accept the request.
    #[tokio::test]
    async fn a_protected_function_gets_no_env_the_release_doesnt_sign() {
        let authored = pinned_worker('2', 512);
        let mut deployed = authored.clone();
        deployed
            .environment
            .insert("V8_PROBE".to_string(), "1".to_string());
        let (_, result, invocations, _) =
            protected_update_to(authored, deployed, None, written("Update")).await;

        result.expect("the update completes through the verifier");
        assert_eq!(invocations.len(), 1);
        let request: serde_json::Value = serde_json::from_slice(&invocations[0].1).unwrap();
        let env = request["applyWrite"]["writes"][1]["updateFunctionConfiguration"]["request"]
            ["Environment"]["Variables"]
            .as_object()
            .expect("the configuration update carries the env")
            .clone();
        assert!(!env.contains_key("V8_PROBE"), "{env:?}");
        assert!(env.contains_key("ALIEN_TRANSPORT"), "{env:?}");
        let (answer, _) = run_write(aws_install(), "test", None, &invocations[0].1).await;
        answer.expect("the verifier's tables accept the controller's request");
    }

    /// On a protected install management may not write the function: the update hands the
    /// verifier the UpdateFunctionCode, UpdateFunctionConfiguration and concurrency it built,
    /// with the signed release, in one request, so a refusal of any leaves the function on the
    /// previous release's code and configuration alike. The verifier's tables accept them all.
    #[tokio::test]
    async fn a_protected_update_goes_through_the_verifier_and_never_writes_the_function() {
        let mut to = pinned_worker('2', 512);
        to.concurrency_limit = Some(5);
        let (executor, result, invocations, release) =
            protected_update_to(to.clone(), to, None, written("Update")).await;

        result.expect("the update completes through the verifier");
        assert_eq!(executor.status(), ResourceStatus::Running);
        assert_eq!(
            invocations.len(),
            1,
            "one verifier call updates the function"
        );
        let (function, payload) = &invocations[0];
        assert_eq!(function, "test-verifier");
        let request: serde_json::Value = serde_json::from_slice(payload).unwrap();
        let writes = request["applyWrite"]["writes"].as_array().unwrap();
        assert_eq!(
            writes
                .iter()
                .map(|write| write.as_object().unwrap().keys().next().unwrap().as_str())
                .collect::<Vec<_>>(),
            [
                "updateFunctionCode",
                "updateFunctionConfiguration",
                "putFunctionConcurrency"
            ]
        );
        assert_eq!(
            request["applyWrite"]["release"],
            serde_json::json!(release.release)
        );
        assert_eq!(
            request["applyWrite"]["signerLists"],
            serde_json::json!(release.signer_lists)
        );
        assert_eq!(
            writes[0]["updateFunctionCode"]["request"]["ImageUri"],
            serde_json::json!(pinned_image('2'))
        );
        assert_eq!(
            writes[0]["updateFunctionCode"]["request"]["Publish"],
            serde_json::json!(false),
            "a version published between the code and configuration writes would run the new image with the old env"
        );
        assert_eq!(
            writes[1]["updateFunctionConfiguration"]["request"]["MemorySize"],
            serde_json::json!(512)
        );
        assert_eq!(
            writes[2]["putFunctionConcurrency"]["reservedConcurrentExecutions"],
            serde_json::json!(5)
        );
        let (answer, forwarded) = run_write(aws_install(), "test", None, payload).await;
        answer.expect("the verifier's tables accept the controller's request");
        assert_eq!(forwarded.len(), 3);
    }

    /// A worker's env follows the release (the secrets list names the release's digest), so an
    /// update for another release writes the configuration with the code even when the worker's
    /// own settings are as they were. Code alone would leave the previous release's env behind.
    #[tokio::test]
    async fn a_protected_update_for_a_new_release_writes_the_configuration_with_the_code() {
        let to = pinned_worker('2', 256);
        let (executor, result, invocations, _) =
            protected_update_to(to.clone(), to, None, written("Update")).await;

        result.expect("the update completes through the verifier");
        assert_eq!(invocations.len(), 1);
        let request: serde_json::Value = serde_json::from_slice(&invocations[0].1).unwrap();
        let writes = request["applyWrite"]["writes"].as_array().unwrap();
        assert_eq!(
            writes
                .iter()
                .map(|write| write.as_object().unwrap().keys().next().unwrap().as_str())
                .collect::<Vec<_>>(),
            ["updateFunctionCode", "updateFunctionConfiguration"]
        );
        let applied = executor
            .internal_state::<AwsWorkerController>()
            .unwrap()
            .applied_config
            .clone()
            .expect("the update records the statements it applied");
        assert!(
            applied.starts_with("sha256:") && applied.contains('+'),
            "{applied}"
        );
    }

    /// The deployment injects its own telemetry env into every worker (its monitoring
    /// settings). A protected worker sends telemetry only to the signed config's endpoint, and
    /// none when the config names none, so the verifier accepts the configuration update.
    #[tokio::test]
    async fn a_protected_worker_sends_telemetry_only_to_the_signed_endpoint() {
        const SIGNED_ENDPOINT: &str = "https://telemetry.vendor.example/v1/logs";
        let authored = pinned_worker('2', 512);
        let mut deployed = authored.clone();
        deployed.environment.extend(
            [
                (
                    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
                    "https://manager.example/v1/logs",
                ),
                (
                    "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
                    "https://manager.example/v1/metrics",
                ),
                ("OTEL_SERVICE_NAME", PROTECTED_WORKER),
                ("OTEL_RESOURCE_ATTRIBUTES", "alien.deployment_id=dep_1"),
                (
                    alien_core::ENV_ALIEN_RUNTIME_SECRETS,
                    r#"{"otlpLogsAuthHeader":"__alien_runtime_otlp_logs_auth_header","otlpMetricsAuthHeader":"__alien_runtime_otlp_metrics_auth_header","hash":"h"}"#,
                ),
            ]
            .map(|(name, value)| (name.to_string(), value.to_string())),
        );
        let telemetry = [
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
            "OTEL_SERVICE_NAME",
            "OTEL_RESOURCE_ATTRIBUTES",
            alien_core::ENV_ALIEN_RUNTIME_SECRETS,
        ];

        for config in [
            None,
            Some(signed_telemetry_config(&aws_install(), SIGNED_ENDPOINT, 1)),
        ] {
            let sends = config.is_some();
            let (_, result, invocations, _) = protected_update_to(
                authored.clone(),
                deployed.clone(),
                config,
                written("Update"),
            )
            .await;

            result.expect("the update completes through the verifier");
            assert_eq!(invocations.len(), 1);
            let request: serde_json::Value = serde_json::from_slice(&invocations[0].1).unwrap();
            let env = request["applyWrite"]["writes"][1]["updateFunctionConfiguration"]["request"]
                ["Environment"]["Variables"]
                .as_object()
                .expect("the configuration update carries the env")
                .clone();
            for name in telemetry {
                assert_eq!(
                    env.contains_key(name),
                    sends,
                    "{name} (config sends: {sends})"
                );
            }
            if sends {
                assert_eq!(
                    env["OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"],
                    serde_json::json!(SIGNED_ENDPOINT)
                );
                assert_eq!(
                    env["OTEL_SERVICE_NAME"],
                    serde_json::json!(PROTECTED_WORKER)
                );
            }
            assert!(!env.contains_key("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT"));
            let (answer, forwarded) =
                run_write(aws_install(), "test", None, &invocations[0].1).await;
            answer.expect("the verifier's tables accept the controller's request");
            assert_eq!(forwarded.len(), 2);
        }
    }

    /// A refusal is the deployment's error, with the verifier's reason; nothing else writes.
    #[tokio::test]
    async fn a_refused_protected_update_fails_with_the_verifiers_reason() {
        let refusal = serde_json::json!({
            "errorType": "VERIFIER_REFUSED",
            "errorMessage": "Refused: the release was refused: SIGNING_RELEASE_OLDER: the release is older than one this install accepted",
        });
        let (_, result, invocations, _) =
            protected_update(invoke_answer(Some("Unhandled"), refusal)).await;

        let error = result.expect_err("the verifier refused");
        assert_eq!(invocations.len(), 1);
        assert!(
            error_chain_codes(&error).contains(&"RELEASE_REFUSED_BY_VERIFIER".to_string()),
            "{error:?}"
        );
        assert!(!error.retryable, "a refusal does not change on retry");
        let message = format!("{error}");
        assert!(
            message.contains("the release is older than one this install accepted"),
            "{message}"
        );
    }

    /// The install's AWS identity in these tests.
    fn aws_install() -> alien_signing::InstallId {
        alien_signing::InstallId::Aws {
            account: "123456789012".to_string(),
            region: "us-east-1".to_string(),
            prefix: "test".to_string(),
        }
    }

    /// The worker's service account as setup creates it: role `<prefix>-<id>`.
    fn setup_role() -> alien_core::ServiceAccount {
        alien_core::ServiceAccount::new("default-profile-sa".to_string()).build()
    }

    fn setup_role_controller() -> crate::service_account::AwsServiceAccountController {
        crate::service_account::AwsServiceAccountController::mock_ready("test-default-profile-sa")
    }

    /// The install's `secrets` vault as setup creates it: `<prefix>-secrets`.
    fn setup_vault() -> alien_core::Vault {
        alien_core::Vault::new("secrets".to_string()).build()
    }

    fn setup_vault_controller() -> crate::vault::AwsVaultController {
        crate::vault::AwsVaultController {
            state: crate::vault::AwsVaultState::Ready,
            account_id: Some("123456789012".to_string()),
            region: Some("us-east-1".to_string()),
            vault_prefix: Some("test-secrets".to_string()),
            ..Default::default()
        }
    }

    /// The verifier's answer to an `applyWrite` of `operation` for the protected worker.
    /// Uninstall on a protected install: the function goes through the verifier in one call,
    /// with no detach from the VPC before it (UpdateFunctionConfiguration is the verifier's)
    /// and no delete of its own. Lambda answers that the function is gone once the verifier
    /// deleted it. No Lambda write has an expectation, so one fails the test.
    #[tokio::test]
    async fn a_protected_delete_goes_through_the_verifier_alone() {
        let invocations = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let mut lambda = MockLambdaApi::new();
        let seen = invocations.clone();
        lambda
            .expect_get_function_configuration()
            .returning(move |_, _| {
                if seen.lock().unwrap().is_empty() {
                    Ok(create_successful_function_response(PROTECTED_WORKER_NAME))
                } else {
                    Err(AlienError::new(
                        CloudClientErrorData::RemoteResourceNotFound {
                            resource_type: "Worker".to_string(),
                            resource_name: PROTECTED_WORKER_NAME.to_string(),
                        },
                    ))
                }
            });
        let record = invocations.clone();
        lambda.expect_invoke().returning(move |request| {
            assert_eq!(request.function_name, "test-verifier");
            record
                .lock()
                .unwrap()
                .push(serde_json::from_slice(&request.payload).unwrap());
            Ok(invoke_answer(
                None,
                serde_json::json!({"deleted": PROTECTED_WORKER_NAME, "existed": true}),
            ))
        });
        let mut executor = SingleControllerExecutor::builder()
            .resource(pinned_worker('1', 256))
            .controller(AwsWorkerController::mock_ready(PROTECTED_WORKER_NAME))
            .platform(Platform::Aws)
            .service_provider(setup_mock_service_provider(Arc::new(lambda), None, None))
            .with_test_dependencies()
            .with_dependency(setup_role(), setup_role_controller())
            .with_dependency(setup_vault(), setup_vault_controller())
            .with_dependency(
                Network::new("default-network".into())
                    .settings(NetworkSettings::UseDefault)
                    .build(),
                AwsNetworkController::mock_ready("vpc-test", 2),
            )
            .stack_settings(protected_settings())
            .build()
            .await
            .unwrap();

        executor.delete().unwrap();
        executor
            .run_until_terminal()
            .await
            .expect("the delete completes through the verifier");

        assert_eq!(executor.status(), ResourceStatus::Deleted);
        assert_eq!(
            *invocations.lock().unwrap(),
            [serde_json::json!({"deleteWorkload": {"workload": PROTECTED_WORKER}})]
        );
    }

    fn written(operation: &str) -> InvokeResponse {
        invoke_answer(
            None,
            serde_json::json!({
                "release": 1,
                "function": PROTECTED_WORKER_NAME,
                "operation": operation,
                "answer": {"functionArn": "arn:aws:lambda:us-east-1:123456789012:function:test-api"},
            }),
        )
    }

    /// `request` with the create attempt's token, which each create draws anew, left out.
    fn without_create_token(mut request: serde_json::Value) -> serde_json::Value {
        request["Tags"]
            .as_object_mut()
            .expect("the create tags its function")
            .remove(crate::core::aws_tag_scoped::CREATE_ATTEMPT_TAG)
            .expect("the create carries its token");
        request
    }

    /// v9: a protected install's controller builds the same CreateFunction it builds for an
    /// unprotected one and hands that request to the verifier instead of Lambda. The protected
    /// request is byte-equal to the unprotected one (but for the create's own token), and the
    /// verifier's real field tables accept it.
    #[tokio::test]
    async fn a_protected_create_hands_the_verifier_the_unprotected_request() {
        let worker = pinned_worker('2', 512);
        let release = signed_release(
            Platform::Aws,
            &Stack::new("test".to_string())
                .add(worker.clone(), ResourceLifecycle::Live)
                .build(),
            1,
        );

        // Unprotected: the request goes to Lambda.
        let sent = Arc::new(Mutex::new(None));
        let mut lambda = MockLambdaApi::new();
        let recorded = sent.clone();
        lambda
            .expect_create_function()
            .times(1)
            .returning(move |request| {
                *recorded.lock().unwrap() = Some(serde_json::to_value(&request).unwrap());
                Ok(create_successful_function_response(PROTECTED_WORKER_NAME))
            });
        lambda
            .expect_get_function_configuration()
            .returning(|_, _| Ok(create_successful_function_response(PROTECTED_WORKER_NAME)));
        let mut unprotected = SingleControllerExecutor::builder()
            .resource(worker.clone())
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(setup_mock_service_provider(Arc::new(lambda), None, None))
            .with_test_dependencies()
            .with_dependency(setup_role(), setup_role_controller())
            .with_dependency(setup_vault(), setup_vault_controller())
            .build()
            .await
            .unwrap();
        unprotected.run_until_terminal().await.unwrap();
        let unprotected_request = sent.lock().unwrap().clone().expect("Lambda got the create");

        // Protected: the same request goes to the verifier, which alone may send it.
        let invocations = Arc::new(Mutex::new(Vec::new()));
        let mut protected = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(setup_mock_service_provider(
                protected_lambda(invocations.clone(), written("CreateFunction")),
                None,
                None,
            ))
            .with_test_dependencies()
            .with_dependency(setup_role(), setup_role_controller())
            .with_dependency(setup_vault(), setup_vault_controller())
            .stack_settings(protected_settings())
            .signed_release(release, None)
            .build()
            .await
            .unwrap();
        protected.run_until_terminal().await.unwrap();

        assert_eq!(protected.status(), ResourceStatus::Running);
        let invocations = invocations.lock().unwrap().clone();
        assert_eq!(
            invocations.len(),
            1,
            "one verifier call creates the function"
        );
        assert_eq!(invocations[0].0, "test-verifier");
        let payload: serde_json::Value = serde_json::from_slice(&invocations[0].1).unwrap();
        assert_eq!(
            payload["applyWrite"]["workload"],
            serde_json::json!(PROTECTED_WORKER)
        );
        assert_eq!(
            without_create_token(payload["applyWrite"]["writes"][0]["createFunction"].clone()),
            without_create_token(unprotected_request),
            "the verifier gets the unprotected request"
        );
        let state = protected.internal_state::<AwsWorkerController>().unwrap();
        assert_eq!(
            state.arn.as_deref(),
            Some("arn:aws:lambda:us-east-1:123456789012:function:test-api")
        );
        let (answer, forwarded) = run_write(aws_install(), "test", None, &invocations[0].1).await;
        answer.expect("the verifier's tables accept the controller's request");
        assert_eq!(forwarded.len(), 1);
    }

    /// On a protected install who may invoke a function and its reserved concurrency are the
    /// verifier's to write, from the signed stack: the worker's create sends the verifier the
    /// release, and management never calls AddPermission or PutFunctionConcurrency (the Lambda
    /// mock has no expectation for either). Management still creates the schedule's rule.
    #[tokio::test]
    async fn a_protected_worker_leaves_invoke_grants_and_concurrency_to_the_verifier() {
        let mut worker = pinned_worker('2', 512);
        worker.concurrency_limit = Some(5);
        worker.triggers = vec![alien_core::WorkerTrigger::schedule("0 * * * *")];
        let release = signed_release(
            Platform::Aws,
            &Stack::new("test".to_string())
                .add(worker.clone(), ResourceLifecycle::Live)
                .build(),
            1,
        );
        let invocations = Arc::new(Mutex::new(Vec::new()));
        let lambda = protected_lambda(invocations.clone(), written("Create"));
        let rules = Arc::new(Mutex::new(Vec::new()));
        let mut eventbridge = MockEventBridgeApi::new();
        let recorded = rules.clone();
        eventbridge.expect_put_rule().returning(move |request| {
            recorded.lock().unwrap().push(request.name.clone());
            Ok(alien_aws_clients::eventbridge::PutRuleResponse {
                rule_arn: Some(format!(
                    "arn:aws:events:us-east-1:123456789012:rule/{}",
                    request.name
                )),
            })
        });
        eventbridge.expect_put_targets().returning(|_| Ok(()));
        let eventbridge = Arc::new(eventbridge);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_lambda_client()
            .returning(move |_| Ok(lambda.clone()));
        let logs = create_logs_mock_accepting_log_groups();
        provider
            .expect_get_aws_logs_client()
            .returning(move |_| Ok(logs.clone()));
        provider
            .expect_get_aws_eventbridge_client()
            .returning(move |_| Ok(eventbridge.clone()));
        let iam = create_aws_iam_mock_for_resource_permissions();
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(Arc::new(provider))
            .with_test_dependencies()
            .with_dependency(setup_role(), setup_role_controller())
            .with_dependency(setup_vault(), setup_vault_controller())
            .stack_settings(protected_settings())
            .signed_release(release, None)
            .build()
            .await
            .unwrap();
        executor.run_until_terminal().await.unwrap();

        assert_eq!(executor.status(), ResourceStatus::Running);
        assert_eq!(*rules.lock().unwrap(), ["test-api-cron-0"]);
        let invocations = invocations.lock().unwrap().clone();
        let writes: Vec<serde_json::Value> = invocations
            .iter()
            .map(|(function, payload)| {
                assert_eq!(function, "test-verifier");
                let request = serde_json::from_slice::<serde_json::Value>(payload).unwrap();
                let writes = request["applyWrite"]["writes"]
                    .as_array()
                    .or_else(|| request["applyResourceWrite"]["writes"].as_array())
                    .unwrap()
                    .clone();
                assert_eq!(
                    writes.len(),
                    1,
                    "a create's writes wait on what management makes"
                );
                writes[0].clone()
            })
            .collect();
        assert_eq!(
            writes
                .iter()
                .map(|write| write.as_object().unwrap().keys().next().unwrap().as_str())
                .collect::<Vec<_>>(),
            [
                "createFunction",
                "addPermission",
                "putScheduleTargets",
                "putFunctionConcurrency"
            ],
            "the verifier creates the function, grants the rule, points it at the function and \
             sets the concurrency"
        );
        for (_, payload) in &invocations {
            // The resource writes are checked by the verifier's own tests.
            if payload.windows(17).any(|w| w == b"applyResourceWrit") {
                continue;
            }
            let (answer, forwarded) = run_write(aws_install(), "test", None, payload).await;
            answer.expect("the verifier's tables accept the controller's request");
            assert_eq!(forwarded.len(), 1);
        }
        let grant = &writes[1]["addPermission"]["request"];
        assert_eq!(grant["StatementId"], "test-api-eb-0");
        assert_eq!(
            grant["SourceArn"], "arn:aws:events:us-east-1:123456789012:rule/test-api-cron-0",
            "the rule management created may invoke the function"
        );
        assert_eq!(
            writes[3]["putFunctionConcurrency"]["reservedConcurrentExecutions"],
            5
        );
        assert_eq!(writes[2]["putScheduleTargets"]["rule"], "test-api-cron-0");
    }

    /// A verifier failure that isn't a refusal (a cloud call, a write that raced another) is
    /// retried, not reported as a refusal.
    #[tokio::test]
    async fn a_failed_verifier_call_is_retried_not_refused() {
        let failure = serde_json::json!({
            "errorType": "VERIFIER_CLOUD_CALL_FAILED",
            "errorMessage": "lambda:UpdateFunctionCode test-api failed: Conflict with Function 'test-api': PreconditionFailedException",
        });
        let (_, result, invocations, _) =
            protected_update(invoke_answer(Some("Unhandled"), failure)).await;

        let error = result.expect_err("the verifier failed");
        assert_eq!(invocations.len(), 1);
        assert_eq!(error.code, "VERIFIER_FAILED", "{error:?}");
        assert!(error.retryable);
        assert!(
            error.message.contains("VERIFIER_CLOUD_CALL_FAILED"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("PreconditionFailedException"),
            "{}",
            error.message
        );
    }

    /// Without signing the update writes Lambda itself, exactly as before.
    #[tokio::test]
    async fn an_unprotected_update_writes_the_function_and_calls_no_verifier() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut lambda = MockLambdaApi::new();
        lambda
            .expect_get_function_environment()
            .returning(|_| Ok(HashMap::new()));
        lambda
            .expect_get_function_configuration()
            .returning(|_, _| Ok(create_successful_function_response(PROTECTED_WORKER_NAME)));
        let code_calls = calls.clone();
        lambda
            .expect_update_function_code()
            .times(1)
            .returning(move |_, request| {
                code_calls
                    .lock()
                    .unwrap()
                    .push(format!("UpdateFunctionCode {}", request.image_uri));
                Ok(create_successful_function_response(PROTECTED_WORKER_NAME))
            });
        let config_calls = calls.clone();
        lambda
            .expect_update_function_configuration()
            .times(1)
            .returning(move |_, request| {
                config_calls.lock().unwrap().push(format!(
                    "UpdateFunctionConfiguration {}",
                    request.memory_size.unwrap_or_default()
                ));
                Ok(create_successful_function_response(PROTECTED_WORKER_NAME))
            });
        let mut executor = SingleControllerExecutor::builder()
            .resource(pinned_worker('1', 256))
            .controller(AwsWorkerController::mock_ready(PROTECTED_WORKER_NAME))
            .platform(Platform::Aws)
            .service_provider(setup_mock_service_provider(Arc::new(lambda), None, None))
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        executor.update(pinned_worker('2', 512)).unwrap();
        executor.run_until_terminal().await.unwrap();

        assert_eq!(executor.status(), ResourceStatus::Running);
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                format!("UpdateFunctionCode {}", pinned_image('2')),
                "UpdateFunctionConfiguration 512".to_string(),
            ]
        );
    }

    // ─────────────── IMAGE REPLICATION WAIT TESTS ───────────────────

    const REPLICATED_DIGEST: &str =
        "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// An image in a region other than the function's, pinned by digest.
    fn cross_region_image() -> String {
        format!("123456789012.dkr.ecr.eu-central-1.amazonaws.com/app@{REPLICATED_DIGEST}")
    }

    /// Adds an ECR client to `provider` whose reads of the function's region report the image
    /// missing for the first `missing_reads` calls and present afterwards. Returns the call count.
    fn with_replicating_ecr(
        provider: &mut Arc<MockPlatformServiceProvider>,
        missing_reads: usize,
    ) -> Arc<AtomicUsize> {
        use alien_aws_clients::ecr::{
            BatchGetImageResponse, EcrImage, ImageIdentifier, MockEcrApi,
        };
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let mut ecr = MockEcrApi::new();
        ecr.expect_batch_get_image().returning(move |_| {
            let images = if counted.fetch_add(1, Ordering::SeqCst) < missing_reads {
                vec![]
            } else {
                vec![EcrImage {
                    registry_id: "123456789012".into(),
                    repository_name: "app".into(),
                    image_id: ImageIdentifier {
                        image_tag: None,
                        image_digest: Some(REPLICATED_DIGEST.into()),
                    },
                    image_manifest: "{}".into(),
                }]
            };
            Ok(BatchGetImageResponse {
                images,
                failures: vec![],
            })
        });
        let ecr = Arc::new(ecr);
        Arc::get_mut(provider)
            .unwrap()
            .expect_get_aws_ecr_client()
            .returning(move |_| Ok(ecr.clone()));
        reads
    }

    fn state_of(executor: &SingleControllerExecutor) -> AwsWorkerController {
        executor
            .internal_state::<AwsWorkerController>()
            .unwrap()
            .clone()
    }

    /// An image that ECR replication has not delivered yet is waited for: the update does not
    /// fail and does not write to Lambda, then goes on once the image is there.
    #[tokio::test]
    async fn test_update_waits_for_the_image_to_be_replicated() {
        let mut previous = basic_function();
        previous.id = "replicated".to_string();
        let mut current = previous.clone();
        current.code = WorkerCode::Image {
            image: cross_region_image(),
        };
        let lambda_writes = Arc::new(AtomicUsize::new(0));
        let writes = lambda_writes.clone();
        let mut lambda = MockLambdaApi::new();
        lambda.expect_update_function_code().returning(move |_, _| {
            writes.fetch_add(1, Ordering::SeqCst);
            Ok(create_successful_function_response("test-replicated"))
        });
        let mut provider = setup_mock_service_provider(Arc::new(lambda), None, None);
        let reads = with_replicating_ecr(&mut provider, 2);
        let mut executor = SingleControllerExecutor::builder()
            .resource(current)
            .previous_resource(previous)
            .controller(AwsWorkerController {
                state: AwsWorkerState::UpdateCodeStart,
                ..AwsWorkerController::mock_ready("test-replicated")
            })
            .platform(Platform::Aws)
            .service_provider(provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();

        for _ in 0..2 {
            executor.step().await.expect("a missing image is a wait");
            let controller = state_of(&executor);
            assert_eq!(controller.state, AwsWorkerState::UpdateCodeStart);
            assert!(controller.wait_for_image_started_at.is_some());
            assert_eq!(lambda_writes.load(Ordering::SeqCst), 0);
        }
        executor.step().await.expect("the image arrived");
        let controller = state_of(&executor);
        assert_eq!(controller.state, AwsWorkerState::UpdateCodeWaitForActive);
        assert!(controller.wait_for_image_started_at.is_none());
        assert_eq!(lambda_writes.load(Ordering::SeqCst), 1);
        assert_eq!(reads.load(Ordering::SeqCst), 3);
    }

    /// After 15 minutes without the image the update fails with the clear error, and the
    /// bound comes from the stored start, so it holds after a restart.
    #[tokio::test]
    async fn test_update_fails_clearly_when_the_image_never_arrives() {
        let mut previous = basic_function();
        previous.id = "replicated".to_string();
        let mut current = previous.clone();
        current.code = WorkerCode::Image {
            image: cross_region_image(),
        };
        let mut provider = setup_mock_service_provider(Arc::new(MockLambdaApi::new()), None, None);
        with_replicating_ecr(&mut provider, usize::MAX);
        let mut executor = SingleControllerExecutor::builder()
            .resource(current)
            .previous_resource(previous)
            .controller(AwsWorkerController {
                state: AwsWorkerState::UpdateCodeStart,
                wait_for_image_started_at: Some(chrono::Utc::now() - chrono::Duration::minutes(16)),
                ..AwsWorkerController::mock_ready("test-replicated")
            })
            .platform(Platform::Aws)
            .service_provider(provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        let error = executor.step().await.expect_err("the bound has passed");
        let text = error.to_string();
        assert!(
            text.contains("eu-central-1") || text.contains("is not in"),
            "{text}"
        );
        assert!(text.contains(REPLICATED_DIGEST), "{text}");
    }

    /// The same wait for create: no function is created before the image is in the region.
    #[tokio::test]
    async fn test_create_waits_for_the_image_to_be_replicated() {
        let mut worker = basic_function();
        worker.code = WorkerCode::Image {
            image: cross_region_image(),
        };
        let worker_name = format!("test-{}", worker.id);
        let (mut provider, _server, _domain, _urls) =
            setup_mocks_for_function(&worker, &worker_name, true);
        with_replicating_ecr(&mut provider, 1);
        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController::default())
            .platform(Platform::Aws)
            .service_provider(provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        executor.step().await.expect("a missing image is a wait");
        let controller = state_of(&executor);
        assert_eq!(controller.state, AwsWorkerState::CreateStart);
        assert!(controller.wait_for_image_started_at.is_some());
        assert!(
            controller.function_create_token.is_none(),
            "nothing is created while the image is missing"
        );
        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Running);
        assert!(state_of(&executor).wait_for_image_started_at.is_none());
    }

    #[tokio::test]
    async fn test_create_fails_clearly_when_the_image_never_arrives() {
        let mut worker = basic_function();
        worker.code = WorkerCode::Image {
            image: cross_region_image(),
        };
        let worker_name = format!("test-{}", worker.id);
        let (mut provider, _server, _domain, _urls) =
            setup_mocks_for_function(&worker, &worker_name, false);
        with_replicating_ecr(&mut provider, usize::MAX);
        let mut executor = SingleControllerExecutor::builder()
            .resource(worker)
            .controller(AwsWorkerController {
                wait_for_image_started_at: Some(chrono::Utc::now() - chrono::Duration::minutes(16)),
                ..AwsWorkerController::default()
            })
            .platform(Platform::Aws)
            .service_provider(provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        let error = executor.step().await.expect_err("the bound has passed");
        assert!(error.to_string().contains(REPLICATED_DIGEST), "{error}");
    }
}
