//! Deployment prerequisite checks.
//!
//! These checks validate that the concrete deployment target/config provides
//! capabilities required by the final stack. They intentionally do not run
//! during `alien build`, because build should validate stack shape without
//! requiring deployment-environment state.

use crate::error::{ErrorData, Result};
use crate::{CheckResult, DeploymentPrerequisiteCheck};
use alien_core::{
    validate_binding_type, ComputeBackend, ComputeCluster, Container, Daemon, DeploymentConfig,
    EndpointAccess, EnvironmentVariable, ExposeProtocol, KubernetesCluster, PermissionProfile,
    PermissionSet, Platform, ResourceEntry, ResourceLifecycle, Stack, StackState, Worker,
};
use alien_error::AlienError;
use alien_permissions::{
    generators::AwsRuntimePermissionsGenerator, BindingTarget, PermissionContext,
};

/// Customer base domains must produce valid hostnames before any routes are created.
pub struct KubernetesBaseDomainCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for KubernetesBaseDomainCheck {
    fn code(&self) -> Option<&'static str> {
        Some("KUBERNETES_BASE_DOMAIN_INVALID")
    }

    fn description(&self) -> &'static str {
        "Kubernetes public endpoint base domain"
    }

    fn should_run(&self, _stack: &Stack, _state: &StackState, config: &DeploymentConfig) -> bool {
        matches!(
            config
                .stack_settings
                .kubernetes
                .as_ref()
                .and_then(|settings| settings.exposure.as_ref()),
            Some(alien_core::KubernetesExposureSettings::CustomBaseDomain { .. })
        )
    }

    async fn check(
        &self,
        stack: &Stack,
        state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        let Some(alien_core::KubernetesExposureSettings::CustomBaseDomain {
            base_domain,
            certificate,
            ..
        }) = config
            .stack_settings
            .kubernetes
            .as_ref()
            .and_then(|settings| settings.exposure.as_ref())
        else {
            return Ok(CheckResult::success());
        };
        let mut failures = Vec::new();
        if !alien_core::access_request_crd::is_valid_kubernetes_label_domain(base_domain) {
            failures.push("Kubernetes baseDomain must be a DNS name without a scheme, port, path, or wildcard".to_string());
        }
        match certificate {
            alien_core::KubernetesCertificateMode::TlsSecretRef(secret) if !secret.secret_name.is_empty() => {},
            alien_core::KubernetesCertificateMode::None => {},
            _ => failures.push("Kubernetes customBaseDomain requires one existing TLS Secret covering all endpoint hostnames, or certificate mode none".to_string()),
        }
        let (answers, still_frozen_gating) = alien_core::surviving_frozen_gate_answers(stack);
        let declined = alien_core::declined_live_resources(
            stack,
            &config.input_values,
            &answers,
            &still_frozen_gating,
            state.platform,
        )
        .map_err(|message| {
            AlienError::new(ErrorData::DeploymentPrerequisiteCheckFailed {
                check_name: self.description().to_string(),
                message,
                platform: Some(state.platform.to_string()),
            })
        })?;
        let mut hosts = std::collections::HashSet::new();
        for (resource_id, entry) in stack.resources() {
            if declined.contains(resource_id) {
                continue;
            }
            let endpoints = entry
                .config
                .downcast_ref::<Container>()
                .map(|resource| resource.public_endpoints.as_slice())
                .or_else(|| {
                    entry
                        .config
                        .downcast_ref::<Daemon>()
                        .map(|resource| resource.public_endpoints.as_slice())
                });
            let labels: Vec<&str> = if let Some(endpoints) = endpoints {
                endpoints
                    .iter()
                    .filter(|endpoint| endpoint.protocol == ExposeProtocol::Http)
                    .map(|endpoint| endpoint.effective_host_label())
                    .collect()
            } else if let Some(worker) = entry.config.downcast_ref::<Worker>() {
                worker
                    .public_endpoints
                    .iter()
                    .map(|endpoint| endpoint.effective_host_label())
                    .collect()
            } else {
                Vec::new()
            };
            for label in labels {
                let host = if label == alien_core::APEX_HOST_LABEL {
                    base_domain.clone()
                } else {
                    format!("{label}.{base_domain}")
                };
                if !alien_core::access_request_crd::is_valid_kubernetes_label_domain(&host) {
                    failures.push(format!(
                        "Public endpoint on '{resource_id}' produces an invalid DNS name: {host}"
                    ));
                } else if !hosts.insert(host.clone()) {
                    failures.push(format!(
                        "More than one public endpoint uses hostname {host}"
                    ));
                }
            }
        }
        if failures.is_empty() {
            Ok(CheckResult::success())
        } else {
            Ok(CheckResult::failed(failures))
        }
    }
}

/// A lone Azure sandbox stack has no resource group to live in when pushed directly.
///
/// Azure sandbox groups are created by the setup package. A direct push adds a resource group
/// only for the other resource types, so a stack whose only Azure resources are sandboxes would
/// never start setup. Once setup has created the sandbox, its state is present and this passes.
pub struct AzureSandboxGroupFromSetupCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for AzureSandboxGroupFromSetupCheck {
    fn code(&self) -> Option<&'static str> {
        Some("AZURE_SANDBOX_GROUP_FROM_SETUP")
    }

    fn description(&self) -> &'static str {
        "Azure sandbox groups come from the setup package"
    }

    fn should_run(&self, stack: &Stack, state: &StackState, _config: &DeploymentConfig) -> bool {
        state.platform == Platform::Azure
            && !stack.resources().any(|(_, entry)| {
                entry.config.resource_type() == alien_core::AzureResourceGroup::RESOURCE_TYPE
            })
    }

    async fn check(
        &self,
        stack: &Stack,
        state: &StackState,
        _config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        let missing: Vec<&str> = stack
            .resources()
            .filter(|(id, entry)| {
                entry.config.downcast_ref::<alien_core::Sandbox>().is_some()
                    && !state.resources.contains_key(id.as_str())
            })
            .map(|(id, _)| id.as_str())
            .collect();
        if missing.is_empty() {
            return Ok(CheckResult::success());
        }
        Ok(CheckResult::failed(vec![format!(
            "Azure sandbox group(s) {} would have no resource group: a stack whose only Azure resources are sandboxes cannot be pushed directly. Sandbox groups come from the setup package; deploy it through setup, or add another Azure resource.",
            missing.join(", ")
        )]))
    }
}

/// The internet declaration requires a prepared gateway; legacy paths stay unchanged.
pub struct SandboxEgressGatewayCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for SandboxEgressGatewayCheck {
    fn code(&self) -> Option<&'static str> {
        Some("SANDBOX_EGRESS_GATEWAY_UNAVAILABLE")
    }

    fn description(&self) -> &'static str {
        "Sandbox internet egress capabilities"
    }

    fn should_run(&self, stack: &Stack, state: &StackState, _config: &DeploymentConfig) -> bool {
        // Azure's gateway is two VMs in the deployment's VNet that setup creates, not a managed
        // Container, so there is no backend to require; the binding refuses a deployment whose
        // setup predates them ("re-run setup"). Google Cloud `internet` is Google's own open
        // outbound path and needs no gateway.
        is_cloud_platform(state.platform)
            && state.platform != Platform::Azure
            && state.platform != Platform::Gcp
            && stack.resources().any(|(_, entry)| {
                entry
                    .config
                    .downcast_ref::<alien_core::Sandbox>()
                    .is_some_and(|sandbox| {
                        matches!(sandbox.egress, alien_core::SandboxEgress::Internet)
                    })
            })
    }

    async fn check(
        &self,
        stack: &Stack,
        state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        // On AWS the gateway is a managed Container, which only the managed backend runs.
        if alien_core::sandbox_egress::has_sandbox_gateway(stack)
            && (state.platform != Platform::Aws
                || matches!(config.compute_backend, Some(ComputeBackend::Horizon(_))))
        {
            return Ok(CheckResult::success());
        }
        Ok(CheckResult::failed(vec!["Sandbox egress internet requires the sandbox egress gateway, a managed Container. Deploy with a managed container backend (computeBackend) and regenerate the deployment plan.".into()]))
    }
}

/// Azure's sandbox binding requires the gateway's admin protocol. A gateway image that predates
/// it fails every internet sandbox create after setup has built the gateway VMs, so refuse the
/// stack while it is still being planned.
pub struct AzureInternetSandboxGatewayProtocolCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for AzureInternetSandboxGatewayProtocolCheck {
    fn code(&self) -> Option<&'static str> {
        Some("AZURE_INTERNET_SANDBOX_UNAVAILABLE")
    }

    fn description(&self) -> &'static str {
        "Azure internet sandboxes need a gateway image that serves its admin protocol"
    }

    fn should_run(&self, stack: &Stack, state: &StackState, _config: &DeploymentConfig) -> bool {
        state.platform == Platform::Azure && alien_core::sandbox_egress::has_internet_sandbox(stack)
    }

    async fn check(
        &self,
        stack: &Stack,
        _state: &StackState,
        _config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        // The gateway mutation always installs this Container for an Azure internet sandbox, so
        // the planned image is the one setup will run. If the Container were missing, the
        // image this release installs is the fallback: the check never passes unread.
        let image = alien_core::sandbox_egress::planned_gateway_image(stack);
        if alien_core::sandbox_egress::gateway_image_serves_admin_protocol(image) {
            Ok(CheckResult::success())
        } else {
            Ok(CheckResult::failed(vec![
                alien_core::sandbox_egress::AZURE_INTERNET_SANDBOX_UNAVAILABLE.into(),
            ]))
        }
    }
}

/// Google Cloud internet egress through the gateway is behind one switch
/// ([`alien_core::gcp_sandbox_gateway::INTERNET_EGRESS_AVAILABLE`]). The compile-time check
/// already refuses it at build and render; this is the backstop for a deployment prepared from a
/// stack that skipped those, so setup never creates the gateway wiring while the switch is off.
pub struct GcpInternetSandboxUnavailableCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for GcpInternetSandboxUnavailableCheck {
    fn code(&self) -> Option<&'static str> {
        Some("GCP_INTERNET_SANDBOX_UNAVAILABLE")
    }

    fn description(&self) -> &'static str {
        "Google Cloud internet sandboxes need an egress gateway that serves the sandbox binding"
    }

    fn should_run(&self, stack: &Stack, state: &StackState, _config: &DeploymentConfig) -> bool {
        state.platform == Platform::Gcp && alien_core::sandbox_egress::has_internet_sandbox(stack)
    }

    async fn check(
        &self,
        stack: &Stack,
        _state: &StackState,
        _config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        if alien_core::gcp_sandbox_gateway::internet_egress_available_for(stack) {
            Ok(CheckResult::success())
        } else {
            Ok(CheckResult::failed(vec![
                alien_core::gcp_sandbox_gateway::INTERNET_SANDBOX_UNAVAILABLE.into(),
            ]))
        }
    }
}

/// Private endpoints must never silently become internet-facing on unsupported targets.
pub struct PrivateEndpointAccessCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for PrivateEndpointAccessCheck {
    fn code(&self) -> Option<&'static str> {
        Some("PRIVATE_ENDPOINT_ACCESS_UNSUPPORTED")
    }

    fn description(&self) -> &'static str {
        "Private endpoint access requires AWS managed containers"
    }

    fn should_run(&self, _stack: &Stack, _state: &StackState, config: &DeploymentConfig) -> bool {
        config.stack_settings.endpoint_access == EndpointAccess::Private
    }

    async fn check(
        &self,
        stack: &Stack,
        state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        if stack.resources().any(|(_, entry)| {
            entry
                .config
                .downcast_ref::<Worker>()
                .is_some_and(|worker| !worker.public_endpoints.is_empty())
                || entry
                    .config
                    .downcast_ref::<Daemon>()
                    .is_some_and(|daemon| !daemon.public_endpoints.is_empty())
        }) {
            return Ok(CheckResult::failed(vec![
                "Private endpoint access is supported only for Container endpoints. Worker and Daemon endpoints require internet access.".to_string(),
            ]));
        }
        if state.platform == Platform::Aws
            && matches!(config.compute_backend, Some(ComputeBackend::Horizon(_)))
        {
            Ok(CheckResult::success())
        } else {
            Ok(CheckResult::failed(vec![
                "Private endpoint access is supported only for AWS managed containers. Choose internet access or deploy to AWS with a managed container backend.".to_string(),
            ]))
        }
    }
}

fn is_cloud_platform(platform: Platform) -> bool {
    matches!(platform, Platform::Aws | Platform::Gcp | Platform::Azure)
}

/// Containers that need a managed container backend. On GCP and Azure the managed egress gateway
/// is a declaration only: setup runs it on its own VMs, so it needs no backend.
fn containers_requiring_backend(stack: &Stack, platform: Platform) -> Vec<String> {
    stack
        .resources()
        .filter(|(resource_id, entry)| {
            (entry.config.downcast_ref::<Container>().is_some()
                || entry.config.downcast_ref::<ComputeCluster>().is_some())
                && !(matches!(platform, Platform::Gcp | Platform::Azure)
                    && alien_core::sandbox_egress::is_managed_gateway(stack, resource_id))
        })
        .map(|(resource_id, _)| resource_id.clone())
        .collect()
}

/// Public HTTP containers whose domain Alien generates. Resources listed in
/// `stackSettings.domains.customDomains` bring their own domain and
/// certificate, so they do not need domain metadata.
fn resources_requiring_domain_metadata(stack: &Stack, config: &DeploymentConfig) -> Vec<String> {
    let custom_domains = config
        .stack_settings
        .domains
        .as_ref()
        .and_then(|domains| domains.custom_domains.as_ref());
    let mut resources = Vec::new();

    for (resource_id, entry) in stack.resources() {
        if custom_domains.is_some_and(|domains| domains.contains_key(resource_id)) {
            continue;
        }
        if let Some(container) = entry.config.downcast_ref::<Container>() {
            if container
                .public_endpoints
                .iter()
                .any(|endpoint| endpoint.protocol == ExposeProtocol::Http)
            {
                resources.push(format!("container '{}' (public endpoint)", resource_id));
            }
        }
    }

    resources
}

/// Resource types a deployment on `platform` must receive as external bindings.
pub fn external_binding_required_types(platform: Platform) -> &'static [&'static str] {
    match platform {
        Platform::Kubernetes => &["storage", "queue", "kv", "artifact-registry", "redis"],
        Platform::Machines => &["storage", "queue", "kv", "vault", "postgres", "redis"],
        _ => &[],
    }
}

/// AWS runtime resource controllers deliberately do not attach data-access
/// policies. An exact resource grant therefore has to target setup-owned
/// infrastructure, whose concrete policy is installed during setup.
pub struct AwsExactPermissionsSetupOwnedCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for AwsExactPermissionsSetupOwnedCheck {
    fn code(&self) -> Option<&'static str> {
        Some("AWS_EXACT_PERMISSION_REQUIRES_SETUP_OWNED_RESOURCE")
    }

    fn description(&self) -> &'static str {
        "AWS exact-resource permissions require setup-owned resources"
    }

    fn should_run(
        &self,
        _stack: &Stack,
        stack_state: &StackState,
        _config: &DeploymentConfig,
    ) -> bool {
        stack_state.platform == Platform::Aws
    }

    async fn check(
        &self,
        stack: &Stack,
        _stack_state: &StackState,
        _config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        let mut errors = Vec::new();

        for (profile_name, profile) in &stack.permissions.profiles {
            collect_live_exact_permission_errors(stack, profile_name, profile, &mut errors);
        }

        if errors.is_empty() {
            Ok(CheckResult::success())
        } else {
            Ok(CheckResult::failed(errors))
        }
    }
}

fn collect_live_exact_permission_errors(
    stack: &Stack,
    profile_name: &str,
    profile: &PermissionProfile,
    errors: &mut Vec<String>,
) {
    for (resource_id, permissions) in profile
        .0
        .iter()
        .filter(|(resource_id, _)| *resource_id != "*")
    {
        if stack.resources.get(resource_id).is_some_and(|entry| {
            entry.lifecycle == ResourceLifecycle::Live && !permissions.is_empty()
        }) {
            errors.push(format!(
                "AWS permission profile '{profile_name}' targets Live resource '{resource_id}'. \
                 Exact-resource data policies are setup-owned and runtime resource controllers cannot author them. \
                 Make '{resource_id}' Frozen or use a stack-scoped ('*') permission."
            ));
        }
    }
}

/// Validates that cloud container deployments have a managed container backend.
pub struct ManagedContainerBackendRequiredCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for ManagedContainerBackendRequiredCheck {
    fn description(&self) -> &'static str {
        "Cloud container deployments require a managed container backend"
    }

    fn should_run(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        _config: &DeploymentConfig,
    ) -> bool {
        is_cloud_platform(stack_state.platform)
            && !containers_requiring_backend(stack, stack_state.platform).is_empty()
    }

    async fn check(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        if matches!(config.compute_backend, Some(ComputeBackend::Horizon(_))) {
            return Ok(CheckResult::success());
        }

        let resources = containers_requiring_backend(stack, stack_state.platform).join(", ");

        Ok(CheckResult::failed(vec![format!(
            "Cloud container deployments require a managed container backend. \
             Found container resources: {resources}. \
             The deployment config must include computeBackend for cloud platforms."
        )]))
    }
}

/// Validates that cloud public HTTP container deployments have domain metadata.
pub struct DomainMetadataRequiredCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for DomainMetadataRequiredCheck {
    fn description(&self) -> &'static str {
        "Cloud public HTTP container deployments require domain metadata"
    }

    fn should_run(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> bool {
        is_cloud_platform(stack_state.platform)
            && !resources_requiring_domain_metadata(stack, config).is_empty()
    }

    async fn check(
        &self,
        stack: &Stack,
        _stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        let resources = resources_requiring_domain_metadata(stack, config);
        if resources.is_empty() || config.domain_metadata.is_some() {
            return Ok(CheckResult::success());
        }

        let resource_list = resources.join(", ");
        Ok(CheckResult::failed(vec![format!(
            "Cloud public HTTP container deployments require domain metadata. \
             Found containers with exposed HTTP ports: {resource_list}. \
             The deployment config must include domainMetadata for cloud platforms."
        )]))
    }
}

/// Validates that AWS Live resource-scoped management permissions are emitted by setup.
pub struct AwsLiveManagementPermissionsSetupCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for AwsLiveManagementPermissionsSetupCheck {
    fn description(&self) -> &'static str {
        "AWS Live management permissions should be setup-owned"
    }

    fn should_run(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        _config: &DeploymentConfig,
    ) -> bool {
        stack_state.platform == Platform::Aws && stack.management().profile().is_some()
    }

    async fn check(
        &self,
        stack: &Stack,
        _stack_state: &StackState,
        _config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        let mut errors = Vec::new();
        let Some(profile) = stack.management().profile() else {
            return Ok(CheckResult::success());
        };

        for (resource_id, permission_set_refs) in
            profile.0.iter().filter(|(scope, _)| *scope != "*")
        {
            let Some(resource_entry) = stack.resources.get(resource_id) else {
                continue;
            };
            if resource_entry.lifecycle != ResourceLifecycle::Live {
                continue;
            }

            for permission_set_ref in permission_set_refs {
                let Some(permission_set) = permission_set_ref
                    .resolve(|name| alien_permissions::get_permission_set(name).cloned())
                else {
                    continue;
                };
                if permission_set.platforms.aws.is_none()
                    || permission_set.id.ends_with("/provision")
                {
                    continue;
                }
                if aws_live_management_permission_is_setup_compilable(
                    resource_id,
                    resource_entry,
                    &permission_set,
                ) {
                    continue;
                }

                errors.push(format!(
                    "AWS management permission '{}' is scoped to Live resource '{}', but setup cannot compile a concrete grant for it before provisioning. The permission requires provider resource context that AWS setup does not know yet.",
                    permission_set.id, resource_id
                ));
            }
        }

        if errors.is_empty() {
            Ok(CheckResult::success())
        } else {
            Ok(CheckResult::failed(errors))
        }
    }
}

fn aws_live_management_permission_is_setup_compilable(
    resource_id: &str,
    resource_entry: &ResourceEntry,
    permission_set: &PermissionSet,
) -> bool {
    // This validates the provider-neutral AWS permission template with
    // concrete setup-shaped values. Backend emitters still own Terraform or
    // CloudFormation rendering details, so AWS permission JSONC should not use
    // backend-only syntax such as CloudFormation ${!Sub} escapes.
    let context = aws_live_management_setup_context(resource_id, resource_entry);
    AwsRuntimePermissionsGenerator::new()
        .generate_policy(permission_set, BindingTarget::Resource, &context)
        .is_ok()
}

fn aws_live_management_setup_context(
    resource_id: &str,
    resource_entry: &ResourceEntry,
) -> PermissionContext {
    let context = PermissionContext::new()
        .with_stack_prefix("stack")
        .with_aws_region("us-east-1")
        .with_aws_account_id("123456789012")
        .with_managing_account_id("210987654321")
        .with_resource_id(resource_id.to_string());

    if resource_entry.config.downcast_ref::<Worker>().is_some() {
        return context.with_resource_name(format!("stack-{resource_id}"));
    }

    if resource_entry
        .config
        .downcast_ref::<KubernetesCluster>()
        .is_some()
    {
        return context.with_resource_name(resource_id.to_string());
    }

    context
}

/// Validates that targeted environment variables resolve to resources in the final stack.
pub struct TargetResourcesResolveCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for TargetResourcesResolveCheck {
    fn description(&self) -> &'static str {
        "Environment variable target resources should resolve"
    }

    fn should_run(
        &self,
        _stack: &Stack,
        _stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> bool {
        config
            .environment_variables
            .variables
            .iter()
            .any(|variable| variable.target_resources.is_some())
    }

    async fn check(
        &self,
        stack: &Stack,
        _stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        let resource_ids = environment_variable_target_resource_ids(stack);
        let mut errors = Vec::new();

        for variable in &config.environment_variables.variables {
            validate_target_resources(variable, &resource_ids, &mut errors);
        }

        if errors.is_empty() {
            Ok(CheckResult::success())
        } else {
            Ok(CheckResult::failed(errors))
        }
    }
}

/// Iterate the stack resources whose types require external bindings on this platform.
fn external_binding_required_resources<'a>(
    stack: &'a Stack,
    stack_state: &StackState,
) -> impl Iterator<Item = (&'a String, &'a ResourceEntry, String)> {
    let required_types = external_binding_required_types(stack_state.platform);
    stack.resources().filter_map(move |(resource_id, entry)| {
        let resource_type = entry.config.resource_type().0.as_ref().to_string();
        if required_types.contains(&resource_type.as_str()) {
            Some((resource_id, entry, resource_type))
        } else {
            None
        }
    })
}

/// Validates that machines infrastructure resources use the Frozen lifecycle.
pub struct MachinesInfrastructureFrozenCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for MachinesInfrastructureFrozenCheck {
    fn code(&self) -> Option<&'static str> {
        Some("MACHINES_INFRASTRUCTURE_MUST_BE_FROZEN")
    }

    fn description(&self) -> &'static str {
        "Machines infrastructure resources must use the Frozen lifecycle"
    }

    fn should_run(
        &self,
        _stack: &Stack,
        stack_state: &StackState,
        _config: &DeploymentConfig,
    ) -> bool {
        stack_state.platform == Platform::Machines
    }

    async fn check(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        _config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        let errors = external_binding_required_resources(stack, stack_state)
            .filter(|(_, entry, _)| entry.lifecycle != ResourceLifecycle::Frozen)
            .map(|(resource_id, _, resource_type)| {
                format!(
                    "Resource '{resource_id}' of type '{resource_type}' must use Frozen lifecycle on platform 'machines'. Machines deployments require setup-owned infrastructure with external bindings."
                )
            })
            .collect::<Vec<_>>();

        if errors.is_empty() {
            Ok(CheckResult::success())
        } else {
            Ok(CheckResult::failed(errors))
        }
    }
}

/// Validates that external bindings exist for platforms that do not provision infrastructure.
pub struct ExternalBindingsRequiredCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for ExternalBindingsRequiredCheck {
    fn code(&self) -> Option<&'static str> {
        Some("EXTERNAL_BINDING_REQUIRED")
    }

    fn description(&self) -> &'static str {
        "External infrastructure resources require matching bindings"
    }

    fn should_run(
        &self,
        _stack: &Stack,
        stack_state: &StackState,
        _config: &DeploymentConfig,
    ) -> bool {
        !external_binding_required_types(stack_state.platform).is_empty()
    }

    async fn check(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        let errors = external_binding_required_resources(stack, stack_state)
            .filter(|(resource_id, _, _)| !config.external_bindings.has(resource_id))
            .map(|(resource_id, _, resource_type)| {
                let hint = if stack_state.platform == Platform::Kubernetes {
                    format!(" Set the Helm value 'infrastructure.{resource_id}' to bind it.")
                } else {
                    String::new()
                };
                format!(
                    "Platform '{}' requires an external binding for infrastructure resource '{resource_id}' of type '{resource_type}'.{hint}",
                    stack_state.platform.as_str()
                )
            })
            .collect::<Vec<_>>();

        if errors.is_empty() {
            Ok(CheckResult::success())
        } else {
            Ok(CheckResult::failed(errors))
        }
    }
}

pub struct ControllerAvailableCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for ControllerAvailableCheck {
    fn code(&self) -> Option<&'static str> {
        Some("RESOURCE_NOT_SUPPORTED")
    }

    fn description(&self) -> &'static str {
        "Every resource has a controller or an external-binding path on the target platform"
    }

    fn should_run(
        &self,
        _stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> bool {
        // Kubernetes is the one target whose controller list is complete in
        // this repository, and only without a cloud behind the cluster.
        stack_state.platform == Platform::Kubernetes && config.base_platform.is_none()
    }

    async fn check(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        _config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        let mut result = CheckResult::success();
        for (id, entry) in stack.resources() {
            let resource_type = entry.config.resource_type();
            let kind = resource_type.as_ref();
            if crate::controller_available::KUBERNETES_CONTROLLER_TYPES.contains(&kind)
                || crate::controller_available::EXTERNAL_BINDING_TYPES.contains(&kind)
            {
                continue;
            }
            result.add_error(format!(
                "Resource '{id}' is a {kind}, which a {platform} deployment without a cloud \
                 behind the cluster can't create: nothing here manages it. Install through \
                 your cloud's Terraform module for a managed cluster (EKS, GKE or AKS), which \
                 creates it, or remove '{id}' from the stack. A resource type that accepts an \
                 external binding can instead be pointed at existing infrastructure with one.",
                platform = stack_state.platform
            ));
        }
        Ok(result)
    }
}

/// Validates that a resource running without Alien control still has a binding.
///
/// Adoption is what records a resource Running with no controller state, on create and on
/// update alike. The binding is the only handle Alien has on such a resource: without it
/// there is nothing to update it against, and nothing to settle a deletion with either.
pub struct ExternalBindingStillBoundCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for ExternalBindingStillBoundCheck {
    fn code(&self) -> Option<&'static str> {
        Some("EXTERNAL_BINDING_REMOVED")
    }

    fn description(&self) -> &'static str {
        "Resources adopted from an external binding must keep one"
    }

    /// Every platform. The reachable case is a cloud override, which is exactly where
    /// `ExternalBindingsRequiredCheck` deliberately does not run.
    fn should_run(
        &self,
        _stack: &Stack,
        _stack_state: &StackState,
        _config: &DeploymentConfig,
    ) -> bool {
        true
    }

    async fn check(
        &self,
        _stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        let errors = stack_state
            .resources
            .iter()
            .filter(|(resource_id, resource_state)| {
                // Whether the release still declares the resource is beside the point:
                // dropping it needs the binding just as much as keeping it does.
                resource_state.status == alien_core::ResourceStatus::Running
                    && resource_state.internal_state.is_none()
                    && !config.external_bindings.has(resource_id.as_str())
            })
            .map(|(resource_id, _)| {
                // Removing the resource and its binding together strands it: the
                // controller-less delete path settles only while the binding is still
                // configured, and a failed deletion is never re-planned.
                format!(
                    "Resource '{resource_id}' was adopted from an external binding that this \
                     release no longer provides, so Alien has no way to resolve it. Restore its \
                     binding. To retire '{resource_id}', keep the binding through the release \
                     that removes the resource, then drop the binding."
                )
            })
            .collect::<Vec<_>>();

        if errors.is_empty() {
            Ok(CheckResult::success())
        } else {
            Ok(CheckResult::failed(errors))
        }
    }
}

fn postgres_password_is_reference(binding: &alien_core::ExternalBinding) -> bool {
    matches!(binding,
        alien_core::ExternalBinding::Postgres(alien_core::PostgresBinding::External(database))
            if !matches!(database.password, alien_core::BindingValue::Value(_))
    )
}

fn redis_password_is_reference(binding: &alien_core::ExternalBinding) -> bool {
    matches!(binding,
        alien_core::ExternalBinding::Redis(alien_core::bindings::RedisBinding::External(server))
            if !matches!(server.password, alien_core::BindingValue::Value(_))
    )
}

/// Validates that provided external bindings match their resource types.
pub struct ExternalBindingsTypeCheck;

#[async_trait::async_trait]
impl DeploymentPrerequisiteCheck for ExternalBindingsTypeCheck {
    fn code(&self) -> Option<&'static str> {
        Some("EXTERNAL_BINDING_TYPE_MISMATCH")
    }

    fn description(&self) -> &'static str {
        "External infrastructure bindings must match their resource types"
    }

    fn should_run(
        &self,
        _stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> bool {
        !external_binding_required_types(stack_state.platform).is_empty()
            || config.external_bindings.0.values().any(|binding| {
                postgres_password_is_reference(binding) || redis_password_is_reference(binding)
            })
    }

    async fn check(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<CheckResult> {
        let mut errors = external_binding_required_resources(stack, stack_state)
            .filter_map(|(resource_id, entry, resource_type)| {
                let binding = config.external_bindings.get(resource_id.as_str())?;
                validate_binding_type(&entry.config, binding).err().map(|_| {
                    format!(
                        "External binding for resource '{resource_id}' must match resource type '{resource_type}'."
                    )
                })
            })
            .collect::<Vec<_>>();

        if stack_state.platform != Platform::Kubernetes {
            for (id, binding) in &config.external_bindings.0 {
                if postgres_password_is_reference(binding) {
                    errors.push(format!("Postgres binding '{id}' uses a password Secret reference, which requires Kubernetes; provide a string password for {}.", stack_state.platform));
                }
                if redis_password_is_reference(binding) {
                    errors.push(format!("Redis binding '{id}' uses a password Secret reference, which requires Kubernetes; provide a string password for {}.", stack_state.platform));
                }
            }
        }

        if errors.is_empty() {
            Ok(CheckResult::success())
        } else {
            Ok(CheckResult::failed(errors))
        }
    }
}

fn environment_variable_target_resource_ids(stack: &Stack) -> Vec<&str> {
    stack
        .resources()
        .filter_map(|(id, entry)| {
            if entry.config.downcast_ref::<Worker>().is_some()
                || entry.config.downcast_ref::<Container>().is_some()
                || entry.config.downcast_ref::<Daemon>().is_some()
            {
                Some(id.as_str())
            } else {
                None
            }
        })
        .collect()
}

fn validate_target_resources(
    variable: &EnvironmentVariable,
    resource_ids: &[&str],
    errors: &mut Vec<String>,
) {
    let Some(patterns) = variable.target_resources.as_ref() else {
        return;
    };

    if patterns.is_empty() {
        errors.push(format!(
            "Environment variable '{}' has an empty targetResources list; omit targetResources to target every resource.",
            variable.name
        ));
        return;
    }

    for pattern in patterns {
        match target_resource_pattern_matches(pattern, resource_ids) {
            Ok(true) => {}
            Ok(false) => errors.push(format!(
                "Environment variable '{}' targetResources pattern '{}' did not match any resource in the final stack.",
                variable.name, pattern
            )),
            Err(reason) => errors.push(format!(
                "Environment variable '{}' targetResources pattern '{}' is invalid: {reason}.",
                variable.name, pattern
            )),
        }
    }
}

fn target_resource_pattern_matches(
    pattern: &str,
    resource_ids: &[&str],
) -> std::result::Result<bool, &'static str> {
    if pattern.is_empty() {
        return Err("patterns cannot be empty");
    }

    let wildcard_count = pattern.matches('*').count();
    if wildcard_count == 0 {
        return Ok(resource_ids
            .iter()
            .any(|resource_id| *resource_id == pattern));
    }

    if wildcard_count != 1 || !pattern.ends_with('*') {
        return Err("only trailing '*' wildcard patterns are supported");
    }

    let prefix = pattern.strip_suffix('*').unwrap_or(pattern);
    Ok(resource_ids
        .iter()
        .any(|resource_id| resource_id.starts_with(prefix)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::PreflightRunner;
    use alien_core::permissions::{ManagementPermissions, PermissionProfile};
    use alien_core::{
        bindings::{KvBinding, StorageBinding},
        permissions::PermissionsConfig,
        AwsCustomCertificateConfig, CertificateStatus, ContainerCode, CustomCertificateConfig,
        CustomDomainConfig, DnsRecordStatus, DomainMetadata, DomainSettings, EnvironmentVariable,
        EnvironmentVariableType, EnvironmentVariablesSnapshot, ExternalBinding, HealthCheck,
        PublicEndpoint, Resource, ResourceDomainInfo, ResourceEntry, ResourceLifecycle,
        ResourceSpec, Storage, Worker, WorkerCode, WorkerPublicEndpoint,
    };
    use indexmap::IndexMap;
    use std::collections::HashMap;

    fn stack_state(platform: Platform) -> StackState {
        StackState::new(platform)
    }

    fn deployment_config() -> DeploymentConfig {
        DeploymentConfig {
            management_external_id: None,
            image_registry: None,
            image_pull_secrets: Vec::new(),
            runtime_identity_audience: None,
            gcp_federation_scope: None,
            release_statements: None,
            signed_config: None,
            installed_setup_marker: None,
            deployment_name: Some("test deployment".to_string()),
            stack_settings: Default::default(),
            management_config: None,
            environment_variables: EnvironmentVariablesSnapshot {
                variables: Vec::new(),
                hash: "empty".to_string(),
                created_at: "2026-05-13T00:00:00Z".to_string(),
            },
            stored_secret_input_ids: None,
            input_values: Default::default(),
            allow_frozen_changes: false,
            setup_run: false,
            setup_run_id: None,
            deployment_id: None,
            compute_backend: None,
            external_bindings: Default::default(),
            base_platform: None,
            label_domain: None,
            observe_label_selector: None,
            observe_all_namespaces: false,
            public_endpoints: None,
            domain_metadata: None,
            monitoring: None,
            manager_url: None,
            deployment_token: None,
            native_image_host: None,
            volume_restores: Vec::new(),
            value_slots: Vec::new(),
            deletion_policy: Default::default(),
        }
    }

    #[tokio::test]
    async fn postgres_password_references_require_kubernetes() {
        let stack = Stack::new("database-stack".into())
            .add(
                alien_core::Postgres::new("database".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        for reference in ["secretRef", "secretKeyRef"] {
            let mut config = deployment_config();
            config.external_bindings = serde_json::from_value(serde_json::json!({
                "database":{"type":"postgres","service":"external","host":"db.example.com","port":5432,"database":"app","username":"app","password":{reference:{"name":"credentials","key":"password"}}}
            })).unwrap();
            for platform in [
                Platform::Aws,
                Platform::Gcp,
                Platform::Azure,
                Platform::Local,
                Platform::Kubernetes,
            ] {
                let state = stack_state(platform);
                let check = ExternalBindingsTypeCheck;
                assert!(check.should_run(&stack, &state, &config));
                assert_eq!(
                    check.check(&stack, &state, &config).await.unwrap().success,
                    platform == Platform::Kubernetes,
                    "{platform:?} {reference}"
                );
            }
        }
    }

    #[tokio::test]
    async fn redis_password_references_require_kubernetes() {
        let stack = Stack::new("cache-stack".into())
            .add(
                alien_core::Redis::new("cache".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let mut config = deployment_config();
        config.external_bindings = serde_json::from_value(serde_json::json!({
            "cache":{"type":"redis","service":"external","host":"cache.example.com","port":6379,"username":"default","password":{"secretKeyRef":{"name":"credentials","key":"password"}}}
        })).unwrap();
        for platform in [Platform::Aws, Platform::Local, Platform::Kubernetes] {
            let state = stack_state(platform);
            let check = ExternalBindingsTypeCheck;
            assert!(check.should_run(&stack, &state, &config));
            assert_eq!(
                check.check(&stack, &state, &config).await.unwrap().success,
                platform == Platform::Kubernetes,
                "{platform:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_key_on_plain_kubernetes_is_refused_before_setup() {
        let stack = Stack::new("keyed".into())
            .add(
                Storage::new("data".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .add(
                alien_core::Key::new("secrets-key".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let state = stack_state(Platform::Kubernetes);
        let mut config = deployment_config();
        let check = ControllerAvailableCheck;
        assert!(check.should_run(&stack, &state, &config));
        let result = check.check(&stack, &state, &config).await.unwrap();
        assert!(!result.success, "{result:?}");
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        assert!(
            result.errors[0].contains("secrets-key"),
            "{:?}",
            result.errors
        );

        // A cloud behind the cluster (EKS, GKE, AKS) supplies the controller.
        config.base_platform = Some(Platform::Aws);
        assert!(!check.should_run(&stack, &state, &config));
        // Other platforms have their own controllers.
        config.base_platform = None;
        assert!(!check.should_run(&stack, &stack_state(Platform::Aws), &config));
    }

    #[tokio::test]
    async fn redis_needs_an_external_binding_on_kubernetes_and_machines() {
        let stack = Stack::new("cache-stack".into())
            .add(
                alien_core::Redis::new("cache".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let config = deployment_config();
        for platform in [Platform::Kubernetes, Platform::Machines] {
            let state = stack_state(platform);
            let result = ExternalBindingsRequiredCheck
                .check(&stack, &state, &config)
                .await
                .unwrap();
            assert!(
                !result.success,
                "{platform:?} must require a binding for Redis"
            );
        }
        // A cloud platform provisions its own server.
        assert!(!ExternalBindingsRequiredCheck.should_run(
            &stack,
            &stack_state(Platform::Aws),
            &config
        ));
    }

    #[tokio::test]
    async fn kubernetes_base_domain_validates_customer_routing_before_deploy() {
        use alien_core::{
            KubernetesCertificateMode, KubernetesExposureSettings, KubernetesIngressRouteProfile,
            KubernetesRouteProfile, KubernetesSettings, KubernetesTlsSecretRef,
        };
        let stack = create_stack(IndexMap::from([(
            "worker".into(),
            create_public_function_entry("worker"),
        )]));
        let state = stack_state(Platform::Kubernetes);
        let mut config = deployment_config();
        let check = KubernetesBaseDomainCheck;
        for (base_domain, valid) in [
            ("app.example.com", true),
            ("acme.internal", true),
            ("https://app.example.com", false),
            ("*.example.com", false),
            ("app.example.com:443", false),
            ("app..example.com", false),
            ("-app.example.com", false),
        ] {
            config.stack_settings.kubernetes = Some(KubernetesSettings {
                cluster: None,
                exposure: Some(KubernetesExposureSettings::CustomBaseDomain {
                    base_domain: base_domain.into(),
                    route: KubernetesRouteProfile::Ingress(KubernetesIngressRouteProfile {
                        ingress_class_name: "nginx".into(),
                        ..Default::default()
                    }),
                    certificate: KubernetesCertificateMode::TlsSecretRef(KubernetesTlsSecretRef {
                        secret_name: "customer-tls".into(),
                        namespace: None,
                    }),
                }),
            });
            assert!(check.should_run(&stack, &state, &config));
            assert_eq!(
                check.check(&stack, &state, &config).await.unwrap().success,
                valid,
                "{base_domain}"
            );
        }
        let Some(KubernetesExposureSettings::CustomBaseDomain {
            base_domain,
            certificate,
            ..
        }) = config
            .stack_settings
            .kubernetes
            .as_mut()
            .unwrap()
            .exposure
            .as_mut()
        else {
            unreachable!()
        };
        *base_domain = "app.example.com".into();
        *certificate = KubernetesCertificateMode::ManagedTlsSecret {
            secret_name_template: "different-{{ resourceId }}".into(),
        };
        assert!(!check.check(&stack, &state, &config).await.unwrap().success);
        let Some(KubernetesExposureSettings::CustomBaseDomain { certificate, .. }) = config
            .stack_settings
            .kubernetes
            .as_mut()
            .unwrap()
            .exposure
            .as_mut()
        else {
            unreachable!()
        };
        *certificate = KubernetesCertificateMode::None;
        let duplicate_stack = create_stack(IndexMap::from([
            ("one".into(), create_public_function_entry("one")),
            ("two".into(), create_public_function_entry("two")),
        ]));
        assert!(
            !check
                .check(&duplicate_stack, &state, &config)
                .await
                .unwrap()
                .success
        );
    }

    #[tokio::test]
    async fn kubernetes_base_domain_ignores_declined_live_endpoints() {
        let mut alternative = create_public_function_entry("alternative");
        alternative.enabled_when = Some("alternativeEnabled".into());
        let mut stack = create_stack(IndexMap::from([
            ("primary".into(), create_public_function_entry("primary")),
            ("alternative".into(), alternative),
        ]));
        stack.inputs = vec![alien_core::StackInputDefinition::deployer_boolean(
            "alternativeEnabled",
            "Alternative",
            "Enable the alternative",
            Some(false),
        )];
        let state = stack_state(Platform::Kubernetes);
        let mut config = deployment_config();
        config.stack_settings.kubernetes = Some(
            serde_json::from_value(serde_json::json!({
                "exposure": {
                    "mode": "customBaseDomain", "baseDomain": "example.com",
                    "route": {"routeApi": "ingress", "ingressClassName": "nginx"},
                    "certificate": {"mode": "none"}
                }
            }))
            .unwrap(),
        );
        for value in [
            None,
            Some(serde_json::json!(false)),
            Some(serde_json::json!("false")),
        ] {
            config.input_values = value
                .map(|value| HashMap::from([("alternativeEnabled".into(), value)]))
                .unwrap_or_default();
            let result = KubernetesBaseDomainCheck
                .check(&stack, &state, &config)
                .await
                .unwrap();
            assert!(
                result.success,
                "declined endpoint must not collide: {result:?}"
            );
        }
        config
            .input_values
            .insert("alternativeEnabled".into(), serde_json::json!(true));
        assert!(
            !KubernetesBaseDomainCheck
                .check(&stack, &state, &config)
                .await
                .unwrap()
                .success
        );
        config
            .input_values
            .insert("alternativeEnabled".into(), serde_json::json!("invalid"));
        assert!(KubernetesBaseDomainCheck
            .check(&stack, &state, &config)
            .await
            .is_err());
        stack.inputs[0].platforms = Some(vec![Platform::Aws]);
        assert!(
            KubernetesBaseDomainCheck
                .check(&stack, &state, &config)
                .await
                .unwrap()
                .success
        );
    }

    #[tokio::test]
    async fn private_endpoints_reject_unsupported_targets() {
        let stack = create_stack(IndexMap::new());
        let mut config = deployment_config();
        config.stack_settings.endpoint_access = EndpointAccess::Private;
        config.compute_backend = Some(horizon_backend());
        let check = PrivateEndpointAccessCheck;
        for platform in [
            Platform::Gcp,
            Platform::Azure,
            Platform::Kubernetes,
            Platform::Machines,
        ] {
            let state = stack_state(platform);
            assert!(check.should_run(&stack, &state, &config));
            let result = check.check(&stack, &state, &config).await.unwrap();
            assert!(
                !result.success,
                "private access must be rejected on {platform}"
            );
            assert!(result.errors[0].contains("only for AWS"));
        }
        let state = stack_state(Platform::Aws);
        assert!(check.check(&stack, &state, &config).await.unwrap().success);
        let worker_stack = create_stack(IndexMap::from([(
            "worker".to_string(),
            create_public_function_entry("worker"),
        )]));
        let result = check.check(&worker_stack, &state, &config).await.unwrap();
        assert!(!result.success);
        assert!(result.errors[0].contains("Worker and Daemon"));
        config.compute_backend = None;
        assert!(!check.check(&stack, &state, &config).await.unwrap().success);
        config.stack_settings.endpoint_access = EndpointAccess::Internet;
        assert!(!check.should_run(&stack, &state, &config));
    }

    fn targeted_env(name: &str, target_resources: Option<Vec<&str>>) -> EnvironmentVariable {
        EnvironmentVariable {
            name: name.to_string(),
            value: "value".to_string(),
            var_type: EnvironmentVariableType::Plain,
            target_resources: target_resources.map(|patterns| {
                patterns
                    .into_iter()
                    .map(std::string::ToString::to_string)
                    .collect()
            }),
        }
    }

    #[tokio::test]
    async fn aws_exact_permissions_reject_live_resources_but_allow_frozen_resources() {
        let check = AwsExactPermissionsSetupOwnedCheck;

        for (lifecycle, expected_success) in [
            (ResourceLifecycle::Live, false),
            (ResourceLifecycle::Frozen, true),
        ] {
            let mut stack = Stack::new("permissions-test".to_string())
                .add(Storage::new("objects".to_string()).build(), lifecycle)
                .build();
            stack.permissions.profiles.insert(
                "content".to_string(),
                PermissionProfile::new().resource("objects", ["storage/data-write"]),
            );

            let result = check
                .check(&stack, &stack_state(Platform::Aws), &deployment_config())
                .await
                .unwrap();
            assert_eq!(result.success, expected_success, "{:?}", result.errors);
        }
    }

    fn domain_metadata(resource_id: &str) -> DomainMetadata {
        DomainMetadata {
            base_domain: "example.com".to_string(),
            public_subdomain: "test".to_string(),
            hosted_zone_id: "zone".to_string(),
            resources: HashMap::from([(
                resource_id.to_string(),
                ResourceDomainInfo {
                    fqdn: format!("{resource_id}.test.example.com"),
                    certificate_id: "cert".to_string(),
                    certificate_status: CertificateStatus::Issued,
                    dns_status: DnsRecordStatus::Active,
                    dns_error: None,
                    certificate_chain: None,
                    private_key: None,
                    issued_at: None,
                    aliases: Vec::new(),
                    endpoints: HashMap::new(),
                },
            )]),
        }
    }

    fn horizon_backend() -> ComputeBackend {
        ComputeBackend::Horizon(alien_core::HorizonConfig {
            url: "https://containers.example.com".to_string(),
            horizon_machine_image: None,
            clusters: HashMap::new(),
        })
    }

    fn create_stack(resources: IndexMap<String, ResourceEntry>) -> Stack {
        Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources,
            permissions: PermissionsConfig::default().with_profile(
                "default",
                PermissionProfile::new().global(["storage/data-read"]),
            ),
            supported_platforms: None,
            inputs: vec![],
        }
    }

    fn create_container_entry(id: &str) -> ResourceEntry {
        ResourceEntry {
            config: Resource::new(
                Container::new(id.to_string())
                    .code(ContainerCode::Image {
                        image: "test:latest".to_string(),
                    })
                    .cpu(ResourceSpec {
                        min: "0.25".to_string(),
                        desired: "0.5".to_string(),
                    })
                    .memory(ResourceSpec {
                        min: "256Mi".to_string(),
                        desired: "512Mi".to_string(),
                    })
                    .replicas(1)
                    .permissions("default".to_string())
                    .port(8080)
                    .build(),
            ),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        }
    }

    fn create_public_container_entry(id: &str) -> ResourceEntry {
        ResourceEntry {
            config: Resource::new(
                Container::new(id.to_string())
                    .code(ContainerCode::Image {
                        image: "test:latest".to_string(),
                    })
                    .cpu(ResourceSpec {
                        min: "0.25".to_string(),
                        desired: "0.5".to_string(),
                    })
                    .memory(ResourceSpec {
                        min: "256Mi".to_string(),
                        desired: "512Mi".to_string(),
                    })
                    .replicas(1)
                    .permissions("default".to_string())
                    .public_endpoint(PublicEndpoint {
                        name: "api".to_string(),
                        port: 8080,
                        protocol: ExposeProtocol::Http,
                        host_label: None,
                        wildcard_subdomains: false,
                    })
                    .build(),
            ),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        }
    }

    fn create_public_tcp_container_with_http_health_entry(id: &str) -> ResourceEntry {
        ResourceEntry {
            config: Resource::new(
                Container::new(id.to_string())
                    .code(ContainerCode::Image {
                        image: "test:latest".to_string(),
                    })
                    .cpu(ResourceSpec {
                        min: "0.25".to_string(),
                        desired: "0.5".to_string(),
                    })
                    .memory(ResourceSpec {
                        min: "256Mi".to_string(),
                        desired: "512Mi".to_string(),
                    })
                    .replicas(1)
                    .permissions("default".to_string())
                    .public_endpoint(PublicEndpoint {
                        name: "transactions".to_string(),
                        port: 7000,
                        protocol: ExposeProtocol::Tcp,
                        host_label: None,
                        wildcard_subdomains: false,
                    })
                    .health_check(HealthCheck {
                        path: "/health".to_string(),
                        port: Some(8080),
                        method: "GET".to_string(),
                        timeout_seconds: 1,
                        failure_threshold: 3,
                        startup_timeout_seconds: None,
                    })
                    .build(),
            ),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        }
    }

    fn create_public_function_entry(id: &str) -> ResourceEntry {
        ResourceEntry {
            config: Resource::new(
                Worker::new(id.to_string())
                    .code(WorkerCode::Image {
                        image: "test:latest".to_string(),
                    })
                    .permissions("default".to_string())
                    .public_endpoint(WorkerPublicEndpoint {
                        name: "api".to_string(),
                        host_label: None,
                        wildcard_subdomains: false,
                    })
                    .build(),
            ),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        }
    }

    fn create_storage_entry(id: &str) -> ResourceEntry {
        ResourceEntry {
            config: Resource::new(Storage::new(id.to_string()).build()),
            lifecycle: ResourceLifecycle::Frozen,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        }
    }

    fn create_live_storage_entry(id: &str) -> ResourceEntry {
        ResourceEntry {
            config: Resource::new(Storage::new(id.to_string()).build()),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        }
    }

    #[tokio::test]
    async fn sandbox_native_internet_is_reported_and_missing_managed_gateway_is_refused() {
        let sandbox = alien_core::Sandbox::new("boxes".into())
            .code(alien_core::SandboxCode::Image {
                image: "s3://example/box.zip".into(),
                bundled_from: None,
            })
            .egress(alien_core::SandboxEgress::Internet)
            .lifecycle(alien_core::SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        let stack = Stack::new("test".into())
            .add(sandbox, ResourceLifecycle::Live)
            .build();
        let mut config = deployment_config();
        let check = SandboxEgressGatewayCheck;
        for platform in [Platform::Aws] {
            let state = stack_state(platform);
            assert!(check.should_run(&stack, &state, &config));
            let result = check.check(&stack, &state, &config).await.unwrap();
            assert!(!result.success);
            assert_eq!(result.status, Some(crate::CheckStatus::Failed));
            assert!(result.warnings.is_empty());
            assert_eq!(result.errors.len(), 1);
        }
        // Google Cloud's `internet` is native open outbound and needs no gateway.
        assert!(!check.should_run(&stack, &stack_state(Platform::Gcp), &config));
        assert!(!check.should_run(&stack, &stack_state(Platform::Kubernetes), &config));
        assert!(!check.should_run(&stack, &stack_state(Platform::Local), &config));
        // Azure's gateway VMs come from setup, so no managed backend is required.
        assert!(!check.should_run(&stack, &stack_state(Platform::Azure), &config));
        config.compute_backend = Some(horizon_backend());
        let result = check
            .check(&stack, &stack_state(Platform::Aws), &config)
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(result.status, Some(crate::CheckStatus::Failed));
        assert_eq!(result.errors.len(), 1);
    }

    /// Setup templates are prepared before a compute backend exists, so preparation installs the
    /// gateway without one. An AWS deployment still needs the managed backend to run it.
    #[tokio::test]
    async fn a_prepared_aws_gateway_still_needs_the_managed_backend() {
        use crate::StackMutation;

        let sandbox = alien_core::Sandbox::new("boxes".into())
            .code(alien_core::SandboxCode::Image {
                image: "s3://example/box.zip".into(),
                bundled_from: None,
            })
            .egress(alien_core::SandboxEgress::Internet)
            .lifecycle(alien_core::SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        let stack = Stack::new("test".into())
            .add(sandbox, ResourceLifecycle::Live)
            .build();
        let state = stack_state(Platform::Aws);
        let mut config = deployment_config();
        let mutation = crate::mutations::SandboxGatewayMutation;
        assert!(mutation.should_run(&stack, &state, &config));
        let prepared = mutation.mutate(stack, &state, &config).await.unwrap();
        assert!(alien_core::sandbox_egress::has_sandbox_gateway(&prepared));

        let check = SandboxEgressGatewayCheck;
        let refused = check.check(&prepared, &state, &config).await.unwrap();
        assert!(!refused.success, "a gateway with no backend to run it");
        assert_eq!(refused.errors.len(), 1);
        assert!(refused.errors[0].contains("managed container backend"));

        config.compute_backend = Some(horizon_backend());
        assert!(
            check
                .check(&prepared, &state, &config)
                .await
                .unwrap()
                .success
        );
    }

    fn sandbox_stack(egress: alien_core::SandboxEgress) -> Stack {
        let sandbox = alien_core::Sandbox::new("boxes".into())
            .code(alien_core::SandboxCode::Image {
                image: "s3://example/box.zip".into(),
                bundled_from: None,
            })
            .egress(egress)
            .lifecycle(alien_core::SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        Stack::new("test".into())
            .add(sandbox, ResourceLifecycle::Live)
            .build()
    }

    /// The stack as preflight leaves it: the gateway installed where the platform has one.
    async fn prepared(stack: Stack, platform: Platform) -> Stack {
        use crate::StackMutation;
        let state = stack_state(platform);
        let config = deployment_config();
        let mutation = crate::mutations::SandboxGatewayMutation;
        if mutation.should_run(&stack, &state, &config) {
            mutation.mutate(stack, &state, &config).await.unwrap()
        } else {
            stack
        }
    }

    /// The deployment backstop of the Google Cloud switch: with the switch on, a prepared
    /// internet stack plans the full gateway path (the gateway Container with the released image)
    /// and passes; the same stack with a gateway image that predates the admin protocol is
    /// refused with the message. Other modes and clouds are not looked at.
    #[tokio::test]
    async fn gcp_internet_deploys_with_a_gateway_that_serves_the_admin_protocol() {
        let check = GcpInternetSandboxUnavailableCheck;
        let config = deployment_config();
        let gcp = stack_state(Platform::Gcp);
        let mut internet = prepared(
            sandbox_stack(alien_core::SandboxEgress::Internet),
            Platform::Gcp,
        )
        .await;
        assert!(check.should_run(&internet, &gcp, &config));
        assert!(alien_core::sandbox_egress::has_sandbox_gateway(&internet));
        assert_eq!(
            alien_core::sandbox_egress::planned_gateway_image(&internet),
            alien_core::sandbox_egress::SANDBOX_EGRESS_GATEWAY_IMAGE
        );
        assert!(check.check(&internet, &gcp, &config).await.unwrap().success);
        for egress in [
            alien_core::SandboxEgress::None,
            alien_core::SandboxEgress::Allow,
        ] {
            let stack = prepared(sandbox_stack(egress), Platform::Gcp).await;
            assert!(!check.should_run(&stack, &gcp, &config));
        }
        for platform in [Platform::Aws, Platform::Azure, Platform::Kubernetes] {
            assert!(!check.should_run(&internet, &stack_state(platform), &config));
        }

        // A released gateway image that predates the admin protocol.
        set_gateway_image(
            &mut internet,
            "ghcr.io/alienplatform/alien-egress-gateway@sha256:d29e0abb15bcf05d3c50d87d8ebc7e8f474e668304aad4a8396daabbaafd53f1",
        );
        let refused = check.check(&internet, &gcp, &config).await.unwrap();
        assert!(!refused.success);
        assert_eq!(
            refused.errors,
            vec![alien_core::gcp_sandbox_gateway::INTERNET_SANDBOX_UNAVAILABLE.to_string()]
        );
    }

    async fn azure_protocol_check(stack: &Stack, platform: Platform) -> Option<CheckResult> {
        let check = AzureInternetSandboxGatewayProtocolCheck;
        let state = stack_state(platform);
        let config = deployment_config();
        if !check.should_run(stack, &state, &config) {
            return None;
        }
        Some(check.check(stack, &state, &config).await.unwrap())
    }

    /// Replaces the image of the gateway Container preparation installed.
    fn set_gateway_image(stack: &mut Stack, image: &str) {
        let entry = stack
            .resources
            .get_mut(alien_core::sandbox_egress::SANDBOX_EGRESS_GATEWAY_ID)
            .expect("gateway installed");
        let mut gateway = entry
            .config
            .downcast_ref::<Container>()
            .expect("gateway is a container")
            .clone();
        gateway.code = alien_core::ContainerCode::Image {
            image: image.into(),
        };
        entry.config = alien_core::Resource::new(gateway);
    }

    #[tokio::test]
    async fn azure_internet_sandbox_is_refused_while_the_gateway_lacks_the_admin_protocol() {
        let mut stack = prepared(
            sandbox_stack(alien_core::SandboxEgress::Internet),
            Platform::Azure,
        )
        .await;
        // A released gateway image that predates the admin protocol.
        set_gateway_image(
            &mut stack,
            "ghcr.io/alienplatform/alien-egress-gateway@sha256:d29e0abb15bcf05d3c50d87d8ebc7e8f474e668304aad4a8396daabbaafd53f1",
        );
        let result = azure_protocol_check(&stack, Platform::Azure)
            .await
            .expect("runs on Azure internet");
        assert!(!result.success);
        assert_eq!(
            result.errors,
            vec!["Azure internet sandboxes are not available in this release. Use egress none or deny, or deploy the sandbox on another cloud.".to_string()]
        );
    }

    #[tokio::test]
    async fn azure_sandboxes_without_internet_egress_are_not_refused() {
        for egress in [
            alien_core::SandboxEgress::None,
            alien_core::SandboxEgress::Allow,
        ] {
            let stack = prepared(sandbox_stack(egress), Platform::Azure).await;
            assert!(azure_protocol_check(&stack, Platform::Azure)
                .await
                .is_none());
        }
    }

    #[tokio::test]
    async fn internet_sandboxes_on_other_platforms_are_not_refused() {
        for platform in [Platform::Aws, Platform::Gcp, Platform::Kubernetes] {
            let stack =
                prepared(sandbox_stack(alien_core::SandboxEgress::Internet), platform).await;
            assert!(
                azure_protocol_check(&stack, platform).await.is_none(),
                "{platform:?}"
            );
        }
    }

    /// The refusal follows the gateway image: the image this release pins, and any image off
    /// the list, pass.
    #[tokio::test]
    async fn azure_internet_sandbox_passes_with_a_gateway_image_that_serves_the_protocol() {
        let pinned = prepared(
            sandbox_stack(alien_core::SandboxEgress::Internet),
            Platform::Azure,
        )
        .await;
        let mut newer = pinned.clone();
        set_gateway_image(
            &mut newer,
            "ghcr.io/alienplatform/alien-egress-gateway@sha256:0000000000000000000000000000000000000000000000000000000000000000",
        );
        for stack in [pinned, newer] {
            let result = azure_protocol_check(&stack, Platform::Azure)
                .await
                .expect("runs on Azure internet");
            assert!(result.success, "{:?}", result.errors);
        }
    }

    #[tokio::test]
    async fn managed_container_backend_fails_without_compute_backend_on_cloud() {
        let mut resources = IndexMap::new();
        resources.insert("api".to_string(), create_container_entry("api"));
        let stack = create_stack(resources);
        let config = deployment_config();
        let check = ManagedContainerBackendRequiredCheck;

        assert!(check.should_run(&stack, &stack_state(Platform::Aws), &config));
        let result = check
            .check(&stack, &stack_state(Platform::Aws), &config)
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.errors[0].contains("managed container backend"));
        assert!(result.errors[0].contains("api"));
    }

    #[tokio::test]
    async fn managed_container_backend_passes_with_compute_backend_on_cloud() {
        let mut resources = IndexMap::new();
        resources.insert("api".to_string(), create_container_entry("api"));
        let stack = create_stack(resources);
        let mut config = deployment_config();
        config.compute_backend = Some(horizon_backend());
        let check = ManagedContainerBackendRequiredCheck;

        let result = check
            .check(&stack, &stack_state(Platform::Aws), &config)
            .await
            .unwrap();

        assert!(result.success);
    }

    /// On GCP and Azure setup runs the gateway on its own VMs: its declaration needs no container
    /// backend, while any application container beside it still does.
    #[tokio::test]
    async fn managed_container_backend_exempts_the_gcp_gateway_declaration() {
        assert_gateway_declaration_needs_no_backend(Platform::Gcp).await;
    }

    #[tokio::test]
    async fn managed_container_backend_exempts_the_azure_gateway_declaration() {
        assert_gateway_declaration_needs_no_backend(Platform::Azure).await;
    }

    async fn assert_gateway_declaration_needs_no_backend(platform: Platform) {
        let config = deployment_config();
        let check = ManagedContainerBackendRequiredCheck;
        let stack = prepared(sandbox_stack(alien_core::SandboxEgress::Internet), platform).await;
        assert!(stack
            .resources
            .contains_key(alien_core::sandbox_egress::SANDBOX_EGRESS_GATEWAY_ID));
        assert!(!check.should_run(&stack, &stack_state(platform), &config));

        let mut with_app = stack.clone();
        with_app
            .resources
            .insert("api".to_string(), create_container_entry("api"));
        assert!(check.should_run(&with_app, &stack_state(platform), &config));
        let result = check
            .check(&with_app, &stack_state(platform), &config)
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.errors[0].contains("Found container resources: api."));
    }

    #[tokio::test]
    async fn managed_container_backend_skips_local_and_kubernetes() {
        let mut resources = IndexMap::new();
        resources.insert("api".to_string(), create_container_entry("api"));
        let stack = create_stack(resources);
        let config = deployment_config();
        let check = ManagedContainerBackendRequiredCheck;

        assert!(!check.should_run(&stack, &stack_state(Platform::Local), &config));
        assert!(!check.should_run(&stack, &stack_state(Platform::Kubernetes), &config));
    }

    #[tokio::test]
    async fn build_time_preflights_allow_cloud_containers_without_deployment_config() {
        let mut resources = IndexMap::new();
        resources.insert("api".to_string(), create_container_entry("api"));
        let stack = create_stack(resources);
        let runner = PreflightRunner::new();

        let result = runner
            .run_build_time_preflights(&stack, Platform::Aws)
            .await
            .unwrap();

        assert!(result.success);
    }

    #[tokio::test]
    async fn domain_metadata_fails_for_public_ingress_on_cloud() {
        let mut resources = IndexMap::new();
        resources.insert("web".to_string(), create_public_container_entry("web"));
        let stack = create_stack(resources);
        let config = deployment_config();
        let check = DomainMetadataRequiredCheck;

        assert!(check.should_run(&stack, &stack_state(Platform::Gcp), &config));
        let result = check
            .check(&stack, &stack_state(Platform::Gcp), &config)
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.errors[0].contains("domain metadata"));
        assert!(result.errors[0].contains("web"));
    }

    #[tokio::test]
    async fn domain_metadata_not_required_for_public_functions_on_cloud() {
        let mut resources = IndexMap::new();
        resources.insert("web".to_string(), create_public_function_entry("web"));
        let stack = create_stack(resources);
        let config = deployment_config();
        let check = DomainMetadataRequiredCheck;

        assert!(!check.should_run(&stack, &stack_state(Platform::Aws), &config));
    }

    #[tokio::test]
    async fn domain_metadata_not_required_for_public_tcp_with_private_http_health_check() {
        let mut resources = IndexMap::new();
        resources.insert(
            "transactions".to_string(),
            create_public_tcp_container_with_http_health_entry("transactions"),
        );
        let stack = create_stack(resources);
        let config = deployment_config();
        let check = DomainMetadataRequiredCheck;

        assert!(!check.should_run(&stack, &stack_state(Platform::Aws), &config));
    }

    #[tokio::test]
    async fn aws_live_management_permissions_allow_worker_dispatch_command() {
        let mut resources = IndexMap::new();
        resources.insert("job".to_string(), create_public_function_entry("job"));
        let mut stack = create_stack(resources);
        stack.permissions.management = ManagementPermissions::override_(
            PermissionProfile::new().resource("job", ["worker/dispatch-command"]),
        );
        let config = deployment_config();
        let check = AwsLiveManagementPermissionsSetupCheck;

        assert!(check.should_run(&stack, &stack_state(Platform::Aws), &config));
        let result = check
            .check(&stack, &stack_state(Platform::Aws), &config)
            .await
            .unwrap();

        assert!(result.success);
    }

    #[tokio::test]
    async fn aws_live_management_permissions_fail_for_unsupported_live_resource_scope() {
        let mut resources = IndexMap::new();
        resources.insert("uploads".to_string(), create_live_storage_entry("uploads"));
        let mut stack = create_stack(resources);
        stack.permissions.management = ManagementPermissions::override_(
            PermissionProfile::new().resource("uploads", ["storage/data-read"]),
        );
        let config = deployment_config();
        let check = AwsLiveManagementPermissionsSetupCheck;

        let result = check
            .check(&stack, &stack_state(Platform::Aws), &config)
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.errors[0].contains("storage/data-read"));
        assert!(result.errors[0].contains("uploads"));
        assert!(result.errors[0].contains("setup cannot compile"));
    }

    #[tokio::test]
    async fn aws_live_management_permissions_ignore_frozen_resource_scope() {
        let mut resources = IndexMap::new();
        resources.insert("uploads".to_string(), create_storage_entry("uploads"));
        let mut stack = create_stack(resources);
        stack.permissions.management = ManagementPermissions::override_(
            PermissionProfile::new().resource("uploads", ["storage/data-read"]),
        );
        let config = deployment_config();
        let check = AwsLiveManagementPermissionsSetupCheck;

        let result = check
            .check(&stack, &stack_state(Platform::Aws), &config)
            .await
            .unwrap();

        assert!(result.success);
    }

    #[tokio::test]
    async fn aws_live_management_permissions_do_not_run_for_gcp_or_azure() {
        let mut resources = IndexMap::new();
        resources.insert("uploads".to_string(), create_live_storage_entry("uploads"));
        let mut stack = create_stack(resources);
        stack.permissions.management = ManagementPermissions::override_(
            PermissionProfile::new().resource("uploads", ["storage/data-read"]),
        );
        let config = deployment_config();
        let check = AwsLiveManagementPermissionsSetupCheck;

        assert!(!check.should_run(&stack, &stack_state(Platform::Gcp), &config));
        assert!(!check.should_run(&stack, &stack_state(Platform::Azure), &config));
    }

    #[tokio::test]
    async fn domain_metadata_passes_when_present() {
        let mut resources = IndexMap::new();
        resources.insert("web".to_string(), create_public_container_entry("web"));
        let stack = create_stack(resources);
        let mut config = deployment_config();
        config.domain_metadata = Some(domain_metadata("web"));
        let check = DomainMetadataRequiredCheck;

        let result = check
            .check(&stack, &stack_state(Platform::Gcp), &config)
            .await
            .unwrap();

        assert!(result.success);
    }

    fn custom_domain_settings(resource_ids: &[&str]) -> DomainSettings {
        DomainSettings {
            custom_domains: Some(
                resource_ids
                    .iter()
                    .map(|id| {
                        (
                            id.to_string(),
                            CustomDomainConfig {
                                domain: format!("{id}.example.com"),
                                endpoints: HashMap::new(),
                                certificate: CustomCertificateConfig {
                                    aws: Some(AwsCustomCertificateConfig {
                                        certificate_arn: format!(
                                            "arn:aws:acm:us-east-1:123456789012:certificate/{id}"
                                        ),
                                    }),
                                    ..Default::default()
                                },
                            },
                        )
                    })
                    .collect(),
            ),
            public_endpoint_target: None,
        }
    }

    #[tokio::test]
    async fn domain_metadata_not_required_when_every_public_container_has_custom_domain() {
        let mut resources = IndexMap::new();
        resources.insert("web".to_string(), create_public_container_entry("web"));
        let stack = create_stack(resources);
        let mut config = deployment_config();
        config.stack_settings.domains = Some(custom_domain_settings(&["web"]));
        let check = DomainMetadataRequiredCheck;

        assert!(!check.should_run(&stack, &stack_state(Platform::Aws), &config));
        let result = check
            .check(&stack, &stack_state(Platform::Aws), &config)
            .await
            .unwrap();
        assert!(result.success, "unexpected errors: {:?}", result.errors);
    }

    #[tokio::test]
    async fn domain_metadata_required_only_for_containers_without_custom_domain() {
        let mut resources = IndexMap::new();
        resources.insert("web".to_string(), create_public_container_entry("web"));
        resources.insert("api".to_string(), create_public_container_entry("api"));
        let stack = create_stack(resources);
        let mut config = deployment_config();
        config.stack_settings.domains = Some(custom_domain_settings(&["web"]));
        let check = DomainMetadataRequiredCheck;

        assert!(check.should_run(&stack, &stack_state(Platform::Aws), &config));
        let result = check
            .check(&stack, &stack_state(Platform::Aws), &config)
            .await
            .unwrap();

        assert!(!result.success);
        assert_eq!(result.errors.len(), 1);
        assert!(result.errors[0].contains("container 'api' (public endpoint)"));
        assert!(!result.errors[0].contains("'web'"));
    }

    #[tokio::test]
    async fn kubernetes_missing_binding_names_the_helm_value() {
        let mut resources = IndexMap::new();
        resources.insert("files".to_string(), create_storage_entry("files"));
        let stack = create_stack(resources);
        let result = ExternalBindingsRequiredCheck
            .check(
                &stack,
                &stack_state(Platform::Kubernetes),
                &deployment_config(),
            )
            .await
            .unwrap();

        assert_eq!(
            result.errors,
            vec![
                "Platform 'kubernetes' requires an external binding for infrastructure resource 'files' of type 'storage'. Set the Helm value 'infrastructure.files' to bind it."
                    .to_string()
            ]
        );
    }

    #[tokio::test]
    async fn machines_infrastructure_requires_external_binding() {
        let mut resources = IndexMap::new();
        resources.insert("uploads".to_string(), create_storage_entry("uploads"));
        let stack = create_stack(resources);
        let config = deployment_config();
        let check = ExternalBindingsRequiredCheck;

        assert_eq!(check.code(), Some("EXTERNAL_BINDING_REQUIRED"));
        assert!(check.should_run(&stack, &stack_state(Platform::Machines), &config));
        let result = check
            .check(&stack, &stack_state(Platform::Machines), &config)
            .await
            .unwrap();

        assert_eq!(
            result.errors,
            vec![
                "Platform 'machines' requires an external binding for infrastructure resource 'uploads' of type 'storage'."
                    .to_string()
            ]
        );
    }

    /// Adopted state is Running with no controller and outputs that came from the binding.
    /// Alien cannot update or adopt such a resource once the binding is gone, so the release
    /// is refused rather than left resolving a target nobody declared.
    #[tokio::test]
    async fn a_release_without_an_adopted_binding_is_refused() {
        let mut resources = IndexMap::new();
        resources.insert("uploads".to_string(), create_storage_entry("uploads"));
        let stack = create_stack(resources);

        let mut state = stack_state(Platform::Aws);
        let mut adopted = alien_core::StackResourceState::new_pending(
            Storage::RESOURCE_TYPE.to_string(),
            Resource::new(Storage::new("uploads".to_string()).build()),
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        adopted.status = alien_core::ResourceStatus::Running;
        adopted.remote_binding_params = Some(serde_json::json!({"bucketName": "theirs"}));
        state.resources.insert("uploads".to_string(), adopted);

        let check = ExternalBindingStillBoundCheck;
        assert_eq!(check.code(), Some("EXTERNAL_BINDING_REMOVED"));

        // Still bound: nothing to say.
        let mut bound = deployment_config();
        bound.external_bindings.insert(
            "uploads",
            ExternalBinding::Storage(StorageBinding::s3("bucket")),
        );
        assert!(check
            .check(&stack, &state, &bound)
            .await
            .unwrap()
            .errors
            .is_empty());

        let result = check
            .check(&stack, &state, &deployment_config())
            .await
            .unwrap();
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        assert!(
            result.errors[0].contains("'uploads'") && result.errors[0].contains("Restore"),
            "the error must name the resource and the way out, got {:?}",
            result.errors
        );
    }

    /// A store bound without remote access carries neither params nor outputs, so the
    /// binding is the only record that it was adopted.
    #[tokio::test]
    async fn a_release_without_a_stateless_binding_is_refused() {
        let mut resources = IndexMap::new();
        resources.insert("uploads".to_string(), create_storage_entry("uploads"));
        let stack = create_stack(resources);

        let mut state = stack_state(Platform::Aws);
        let mut adopted = alien_core::StackResourceState::new_pending(
            Storage::RESOURCE_TYPE.to_string(),
            Resource::new(Storage::new("uploads".to_string()).build()),
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        adopted.status = alien_core::ResourceStatus::Running;
        assert!(
            adopted.internal_state.is_none()
                && adopted.remote_binding_params.is_none()
                && adopted.outputs.is_none(),
            "the fixture must carry no controller state and no binding-derived state"
        );
        state.resources.insert("uploads".to_string(), adopted);

        let result = ExternalBindingStillBoundCheck
            .check(&stack, &state, &deployment_config())
            .await
            .unwrap();
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        assert!(
            result.errors[0].contains("'uploads'"),
            "the error must name the resource, got {:?}",
            result.errors
        );
    }

    /// Retiring an adopted resource takes two releases: the deletion settles only while the
    /// binding is still configured, and a deletion that fails is never planned again. Dropping
    /// both at once has to be refused here, because nothing downstream can recover it.
    #[tokio::test]
    async fn dropping_an_adopted_resource_and_its_binding_together_is_refused() {
        // The release removed 'uploads' outright, so the target stack no longer declares it.
        let stack = create_stack(IndexMap::new());

        let mut state = stack_state(Platform::Aws);
        let mut adopted = alien_core::StackResourceState::new_pending(
            Storage::RESOURCE_TYPE.to_string(),
            Resource::new(Storage::new("uploads".to_string()).build()),
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        adopted.status = alien_core::ResourceStatus::Running;
        state.resources.insert("uploads".to_string(), adopted);

        let check = ExternalBindingStillBoundCheck;

        // Keeping the binding through this release is the supported way out, so it must pass.
        let mut bound = deployment_config();
        bound.external_bindings.insert(
            "uploads",
            ExternalBinding::Storage(StorageBinding::s3("bucket")),
        );
        assert!(
            check
                .check(&stack, &state, &bound)
                .await
                .unwrap()
                .errors
                .is_empty(),
            "removing the resource while the binding stays must be allowed"
        );

        let result = check
            .check(&stack, &state, &deployment_config())
            .await
            .unwrap();
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        assert!(
            result.errors[0].contains("'uploads'") && result.errors[0].contains("keep the binding"),
            "the error must name the resource and the order that works, got {:?}",
            result.errors
        );
    }

    /// Setup delivers frozen resources through an importer, which always serializes the
    /// controller into the state. That controller is what keeps them out of this check:
    /// Alien can still drive them, so a missing binding costs nothing.
    #[tokio::test]
    async fn a_setup_delivered_resource_is_not_treated_as_adopted() {
        let mut resources = IndexMap::new();
        resources.insert("uploads".to_string(), create_storage_entry("uploads"));
        let stack = create_stack(resources);

        let mut state = stack_state(Platform::Aws);
        let mut delivered = alien_core::StackResourceState::new_pending(
            Storage::RESOURCE_TYPE.to_string(),
            Resource::new(Storage::new("uploads".to_string()).build()),
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        delivered.status = alien_core::ResourceStatus::Running;
        delivered.internal_state = Some(serde_json::json!({
            "type": "AwsStorageController",
            "_controllerStateVersion": 1,
            "state": "ready",
        }));
        state.resources.insert("uploads".to_string(), delivered);

        let result = ExternalBindingStillBoundCheck
            .check(&stack, &state, &deployment_config())
            .await
            .unwrap();
        assert!(result.errors.is_empty(), "{:?}", result.errors);
    }

    #[tokio::test]
    async fn machines_infrastructure_must_be_frozen() {
        let mut resources = IndexMap::new();
        resources.insert("uploads".to_string(), create_live_storage_entry("uploads"));
        let stack = create_stack(resources);
        let mut config = deployment_config();
        config.external_bindings.insert(
            "uploads",
            ExternalBinding::Storage(StorageBinding::s3("bucket")),
        );
        let check = MachinesInfrastructureFrozenCheck;

        assert_eq!(check.code(), Some("MACHINES_INFRASTRUCTURE_MUST_BE_FROZEN"));
        assert!(check.should_run(&stack, &stack_state(Platform::Machines), &config));
        assert!(!check.should_run(&stack, &stack_state(Platform::Kubernetes), &config));
        let result = check
            .check(&stack, &stack_state(Platform::Machines), &config)
            .await
            .unwrap();

        assert_eq!(
            result.errors,
            vec![
                "Resource 'uploads' of type 'storage' must use Frozen lifecycle on platform 'machines'. Machines deployments require setup-owned infrastructure with external bindings."
                    .to_string()
            ]
        );
    }

    #[tokio::test]
    async fn machines_infrastructure_rejects_binding_type_mismatch() {
        let mut resources = IndexMap::new();
        resources.insert("uploads".to_string(), create_storage_entry("uploads"));
        let stack = create_stack(resources);
        let mut config = deployment_config();
        config.external_bindings.insert(
            "uploads",
            ExternalBinding::Kv(KvBinding::redis("redis://cache")),
        );
        let check = ExternalBindingsTypeCheck;

        assert_eq!(check.code(), Some("EXTERNAL_BINDING_TYPE_MISMATCH"));
        let result = check
            .check(&stack, &stack_state(Platform::Machines), &config)
            .await
            .unwrap();

        assert_eq!(
            result.errors,
            vec![
                "External binding for resource 'uploads' must match resource type 'storage'."
                    .to_string()
            ]
        );

        // A missing binding is the required-check's finding, not a type mismatch.
        let empty_config = deployment_config();
        let result = ExternalBindingsTypeCheck
            .check(&stack, &stack_state(Platform::Machines), &empty_config)
            .await
            .unwrap();
        assert!(result.success);
    }

    #[tokio::test]
    async fn machines_infrastructure_passes_with_frozen_matching_binding() {
        let mut resources = IndexMap::new();
        resources.insert("uploads".to_string(), create_storage_entry("uploads"));
        let stack = create_stack(resources);
        let mut config = deployment_config();
        config.external_bindings.insert(
            "uploads",
            ExternalBinding::Storage(StorageBinding::s3("bucket")),
        );

        for result in [
            MachinesInfrastructureFrozenCheck
                .check(&stack, &stack_state(Platform::Machines), &config)
                .await
                .unwrap(),
            ExternalBindingsRequiredCheck
                .check(&stack, &stack_state(Platform::Machines), &config)
                .await
                .unwrap(),
            ExternalBindingsTypeCheck
                .check(&stack, &stack_state(Platform::Machines), &config)
                .await
                .unwrap(),
        ] {
            assert!(result.success);
            assert!(result.errors.is_empty());
        }
    }

    #[tokio::test]
    async fn target_resources_allows_global_exact_and_suffix_patterns() {
        let mut resources = IndexMap::new();
        resources.insert("api".to_string(), create_container_entry("api"));
        resources.insert(
            "deepstore-agent-write".to_string(),
            create_container_entry("deepstore-agent-write"),
        );
        let stack = create_stack(resources);
        let mut config = deployment_config();
        config.environment_variables.variables = vec![
            targeted_env("GLOBAL", None),
            targeted_env("STAR_ALL", Some(vec!["*"])),
            targeted_env("API_KEY", Some(vec!["api"])),
            targeted_env("DEEPSTORE_MODE", Some(vec!["deepstore-agent-*"])),
        ];
        let check = TargetResourcesResolveCheck;

        assert!(check.should_run(&stack, &stack_state(Platform::Aws), &config));
        let result = check
            .check(&stack, &stack_state(Platform::Aws), &config)
            .await
            .unwrap();

        assert!(result.success);
    }

    #[tokio::test]
    async fn target_resources_rejects_patterns_that_only_match_non_compute_resources() {
        let mut resources = IndexMap::new();
        resources.insert("api".to_string(), create_container_entry("api"));
        resources.insert("storage".to_string(), create_storage_entry("storage"));
        let stack = create_stack(resources);
        let mut config = deployment_config();
        config.environment_variables.variables =
            vec![targeted_env("STORAGE_ONLY", Some(vec!["storage"]))];
        let check = TargetResourcesResolveCheck;

        let result = check
            .check(&stack, &stack_state(Platform::Aws), &config)
            .await
            .unwrap();

        assert!(!result.success);
        let errors = result.errors.join("\n");
        assert!(errors.contains("STORAGE_ONLY"));
        assert!(errors.contains("storage"));
    }

    #[tokio::test]
    async fn target_resources_rejects_empty_unmatched_and_invalid_patterns() {
        let mut resources = IndexMap::new();
        resources.insert("api".to_string(), create_container_entry("api"));
        let stack = create_stack(resources);
        let mut config = deployment_config();
        config.environment_variables.variables = vec![
            targeted_env("EMPTY", Some(vec![])),
            targeted_env("MISSING", Some(vec!["worker"])),
            targeted_env("BAD_WILDCARD", Some(vec!["api*extra"])),
            targeted_env("MISS_WILDCARD", Some(vec!["worker-*"])),
        ];
        let check = TargetResourcesResolveCheck;

        let result = check
            .check(&stack, &stack_state(Platform::Aws), &config)
            .await
            .unwrap();

        assert!(!result.success);
        let errors = result.errors.join("\n");
        assert!(errors.contains("EMPTY"));
        assert!(errors.contains("empty targetResources list"));
        assert!(errors.contains("MISSING"));
        assert!(errors.contains("worker"));
        assert!(errors.contains("BAD_WILDCARD"));
        assert!(errors.contains("api*extra"));
        assert!(errors.contains("MISS_WILDCARD"));
        assert!(errors.contains("worker-*"));
    }

    #[tokio::test]
    async fn a_lone_azure_sandbox_pushed_directly_is_refused_until_setup_created_it() {
        let sandbox = alien_core::Sandbox::new("boxes".into())
            .code(alien_core::SandboxCode::Image {
                image: "example.azurecr.io/box:1".into(),
                bundled_from: None,
            })
            .egress(alien_core::SandboxEgress::None)
            .lifecycle(alien_core::SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        let stack = Stack::new("test".into())
            .add(sandbox.clone(), ResourceLifecycle::Frozen)
            .build();
        let config = deployment_config();
        let check = AzureSandboxGroupFromSetupCheck;
        assert_eq!(check.code(), Some("AZURE_SANDBOX_GROUP_FROM_SETUP"));

        let state = stack_state(Platform::Azure);
        assert!(check.should_run(&stack, &state, &config));
        let refused = check.check(&stack, &state, &config).await.unwrap();
        assert!(!refused.success);
        assert!(refused.errors[0].contains("setup package"));
        assert!(!check.should_run(&stack, &stack_state(Platform::Aws), &config));

        // Setup created the group: the sandbox is in state, so updates pass.
        let mut state = stack_state(Platform::Azure);
        state.resources.insert(
            "boxes".to_string(),
            alien_core::StackResourceState::new_pending(
                alien_core::Sandbox::RESOURCE_TYPE.to_string(),
                Resource::new(sandbox),
                Some(ResourceLifecycle::Frozen),
                Vec::new(),
            ),
        );
        assert!(check.check(&stack, &state, &config).await.unwrap().success);

        // Another Azure resource makes the direct push add a resource group.
        let with_storage = Stack::new("test".into())
            .add(
                Storage::new("uploads".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .add(
                alien_core::AzureResourceGroup::new("default-resource-group".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        assert!(!check.should_run(&with_storage, &stack_state(Platform::Azure), &config));
    }
}
