use crate::{
    dependencies::validate_acyclic,
    emitters::{
        aws::{
            helpers::{
                list_parameter_value, CONDITION_HAS_MANAGEMENT_EXTERNAL_ID,
                PARAM_MANAGEMENT_EXTERNAL_ID,
            },
            machine_availability_zones,
        },
        enabled,
    },
    inline_policy::{
        consolidate_role_inline_policies, expression_references, validate_role_policy_limits,
    },
    json_text::{
        lower_json_strings, CERTIFICATE_ARN_PATTERN, JSON_SAFE_TEXT_CONSTRAINT,
        JSON_SAFE_TEXT_PATTERN,
    },
    registry::CfRegistry,
    template::{
        CfExpression, CfMapping, CfOutput, CfParameter, CfResource, CfRule, CfRuleAssertion,
        CfTemplate,
    },
};
use alien_core::{
    import::{EmitContext, CURRENT_SETUP_IMPORT_FORMAT_VERSION},
    CapacityGroup, CapacityGroupScalePolicy, ComputeCluster, ComputePoolSelection, Container,
    Daemon, DeploymentModel, DomainSettings, ErrorData, ExposeProtocol, HeartbeatsMode, Key,
    KubernetesCluster, KubernetesSettings, Network, NetworkSettings, Platform, RemoteBindings,
    RemoteStackManagement, ResourceLifecycle, Result, Sandbox, SetupFormat, Stack,
    StackInputDefaultValue, StackInputDefinition, StackInputKind, StackInputProvider,
    StackSettings, Storage, TelemetryMode, UpdatesMode, Worker, WorkerCode,
    MANAGEMENT_EXTERNAL_ID_MAX_LENGTH, MANAGEMENT_EXTERNAL_ID_MIN_LENGTH,
    MANAGEMENT_EXTERNAL_ID_PARAMETER_PATTERN, MANAGEMENT_EXTERNAL_ID_REQUIRED_PARAMETER_PATTERN,
};
use alien_error::AlienError;
use indexmap::{indexmap, IndexMap};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::collections::{HashMap, HashSet};

const TEMPLATE_VERSION: &str = "2010-09-09";

const PARAM_TOKEN: &str = "Token";
const PARAM_MANAGING_ROLE_ARN: &str = "ManagingRoleArn";
const PARAM_MANAGING_ACCOUNT_ID: &str = "ManagingAccountId";
const PARAM_ENDPOINT_ACCESS: &str = "EndpointAccess";
const PARAM_NETWORK_MODE: &str = "NetworkMode";
const PARAM_VPC_CIDR: &str = "VpcCidr";
const PARAM_AVAILABILITY_ZONES: &str = "AvailabilityZones";
const PARAM_VPC_ID: &str = "VpcId";
const PARAM_PUBLIC_SUBNET_IDS: &str = "PublicSubnetIds";
const PARAM_PRIVATE_SUBNET_IDS: &str = "PrivateSubnetIds";
const PARAM_SECURITY_GROUP_IDS: &str = "SecurityGroupIds";
const PARAM_DOMAIN_NAME: &str = "DomainName";
const PARAM_DOMAIN_RESOURCE: &str = "DomainResource";
const PARAM_HOSTED_ZONE_ID: &str = "HostedZoneId";
const PARAM_CERTIFICATE_ARN: &str = "CertificateArn";
const PARAM_UPDATES_MODE: &str = "UpdatesMode";
const PARAM_TELEMETRY_MODE: &str = "TelemetryMode";
const PARAM_HEARTBEATS_MODE: &str = "HeartbeatsMode";

const CONDITION_NETWORK_CREATE_AZ2: &str = "NetworkCreateUseAz2";
const CONDITION_NETWORK_CREATE_AZ3: &str = "NetworkCreateUseAz3";
const CONDITION_NETWORK_AZ2: &str = "NetworkUseAz2";
const CONDITION_NETWORK_AZ3: &str = "NetworkUseAz3";
const CONDITION_NETWORK_MODE_CREATE: &str = "NetworkModeCreate";
const CONDITION_NETWORK_MODE_USE_EXISTING: &str = "NetworkModeUseExisting";
const CONDITION_HAS_VPC_CIDR: &str = "HasVpcCidr";
const CONDITION_HAS_DOMAIN_NAME: &str = "HasDomainName";

const OUTPUT_SOURCE_KIND: &str = "DeploymentSourceKind";
const OUTPUT_DEPLOYMENT_ID: &str = "DeploymentId";
const OUTPUT_RESOURCE_PREFIX: &str = "DeploymentResourcePrefix";
const OUTPUT_PLATFORM: &str = "DeploymentPlatform";
const OUTPUT_BASE_PLATFORM: &str = "DeploymentBasePlatform";
const OUTPUT_REGION: &str = "DeploymentRegion";
const OUTPUT_SETUP_TARGET: &str = "DeploymentSetupTarget";
const OUTPUT_SETUP_IMPORT_FORMAT_VERSION: &str = "DeploymentSetupImportFormatVersion";
const OUTPUT_SETUP_FINGERPRINT: &str = "DeploymentSetupFingerprint";
const OUTPUT_SETUP_FINGERPRINT_VERSION: &str = "DeploymentSetupFingerprintVersion";
const OUTPUT_MANAGEMENT_CONFIG: &str = "DeploymentManagementConfig";
const OUTPUT_STACK_SETTINGS: &str = "DeploymentStackSettings";
/// The custom resource that registers the stack with the service.
pub const REGISTRATION_RESOURCE: &str = "DeploymentRegistration";
/// Its property that changes with every protected setup template (see `add_setup_revision`).
pub const SETUP_REVISION: &str = "SetupRevision";
const OUTPUT_RESOURCES: &str = "DeploymentResources";
const OUTPUT_RESOURCES_CHUNK_BYTES: usize = 3_500;
const STANDARD_OUTPUT_COUNT: usize = 12;
const CLOUDFORMATION_MAX_OUTPUTS: usize = 200;
/// `Fn::Sub` variable carrying one registration entry's JSON text.
const MAPPING_REGIONAL_CUSTOM_RESOURCE_SERVICE_TOKENS: &str = "RegionalCustomResourceServiceTokens";
const MAPPING_SERVICE_TOKEN_KEY: &str = "ServiceToken";
const RULE_SUPPORTED_AWS_REGION: &str = "SupportedAwsRegion";
const RULE_CUSTOM_DOMAIN_CERTIFICATE: &str = "CustomDomainCertificate";
const RULE_SANDBOX_IMAGE_CONNECTIONS_NETWORK: &str = "SandboxImageConnectionsNeedCreatedNetwork";

/// Registration behavior for the generated CloudFormation template.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(
    tag = "mode",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RegistrationMode {
    /// Register through a CloudFormation custom resource.
    CustomResource {
        lambda_arn: String,
        callback_url: Option<String>,
    },
    /// Register through a same-region CloudFormation custom resource.
    RegionalCustomResource {
        lambda_arns_by_region: IndexMap<String, String>,
        callback_url: Option<String>,
    },
    /// Emit stack outputs that can be registered out of band.
    OutputsFallback,
    /// Emit both the custom resource and stack outputs.
    Both {
        lambda_arn: String,
        callback_url: Option<String>,
    },
    /// Emit both a same-region custom resource and stack outputs.
    RegionalBoth {
        lambda_arns_by_region: IndexMap<String, String>,
        callback_url: Option<String>,
    },
}

impl RegistrationMode {
    fn service_token(&self, template: &mut CfTemplate) -> Result<Option<CfExpression>> {
        match self {
            RegistrationMode::CustomResource { lambda_arn, .. }
            | RegistrationMode::Both { lambda_arn, .. } => {
                Ok(Some(CfExpression::from(lambda_arn.clone())))
            }
            RegistrationMode::RegionalCustomResource {
                lambda_arns_by_region,
                ..
            }
            | RegistrationMode::RegionalBoth {
                lambda_arns_by_region,
                ..
            } => regional_service_token(template, lambda_arns_by_region).map(Some),
            RegistrationMode::OutputsFallback => Ok(None),
        }
    }

    fn emits_outputs(&self) -> bool {
        matches!(
            self,
            RegistrationMode::OutputsFallback
                | RegistrationMode::Both { .. }
                | RegistrationMode::RegionalBoth { .. }
        )
    }

    fn callback_url(&self) -> Option<&str> {
        match self {
            RegistrationMode::CustomResource { callback_url, .. }
            | RegistrationMode::RegionalCustomResource { callback_url, .. }
            | RegistrationMode::Both { callback_url, .. }
            | RegistrationMode::RegionalBoth { callback_url, .. } => callback_url.as_deref(),
            RegistrationMode::OutputsFallback => None,
        }
    }

    pub fn supported_regions(&self) -> Vec<String> {
        match self {
            RegistrationMode::RegionalCustomResource {
                lambda_arns_by_region,
                ..
            }
            | RegistrationMode::RegionalBoth {
                lambda_arns_by_region,
                ..
            } => lambda_arns_by_region.keys().cloned().collect(),
            RegistrationMode::CustomResource { .. }
            | RegistrationMode::Both { .. }
            | RegistrationMode::OutputsFallback => Vec::new(),
        }
    }
}

/// Options for CloudFormation generation.
pub struct CloudFormationOptions<'a> {
    /// Per-`(ResourceType, Platform)` emitter dispatch. Most callers pass
    /// [`CfRegistry::built_in()`]; plugin-aware callers extend it before
    /// passing.
    pub registry: &'a CfRegistry,
    pub target: CloudFormationTarget,
    /// The stack before setup preflights. Compute parameter bounds come from
    /// planning it, as the runtime does: preflights materialize a pool the source
    /// left undeclared exactly like a declared one, so only the source still tells
    /// which pools the developer bounded.
    pub source_stack: &'a Stack,
    pub stack_settings: StackSettings,
    pub setup_target: String,
    pub setup_fingerprint: String,
    pub setup_fingerprint_version: u32,
    pub registration: RegistrationMode,
    pub description: Option<String>,
    /// How strictly the template constrains who may manage the stack. The
    /// default leaves both parameters as open as they have always been.
    pub management_trust: ManagementTrustOptions,
    /// What a protected template pins from the CLI build: the machine-image publisher and the
    /// verifier image. Unprotected templates ignore it.
    pub pins: alien_core::SetupPins,
}

/// Constraints on the parameters that decide who may assume the roles a
/// template creates for its managing identity.
///
/// Both are off by default. Turning one on only narrows the values a
/// parameter accepts: the resources and trust policies stay the same, so an
/// installed stack that already satisfies the constraint updates in place.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagementTrustOptions {
    /// Make `ManagementExternalId` required: no default, and an empty value is
    /// refused at parameter validation, before anything is created or updated.
    /// Every stack from such a template trusts the managing role only with the
    /// `sts:ExternalId` condition.
    pub require_external_id: bool,
    /// When not empty, `ManagingRoleArn` must be exactly one of these IAM role
    /// ARNs. List every role installed stacks may still name, not only the
    /// current one, or those stacks can no longer be updated.
    pub allowed_managing_role_arns: Vec<String>,
}

/// CloudFormation setup target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudFormationTarget {
    Aws,
    Eks,
}

impl CloudFormationTarget {
    /// The cloud platform whose CloudFormation emitters back this target.
    pub fn cloud_platform(self) -> Platform {
        match self {
            CloudFormationTarget::Aws | CloudFormationTarget::Eks => Platform::Aws,
        }
    }

    /// Stable target name used in setup metadata and package outputs.
    pub fn name(self) -> &'static str {
        match self {
            CloudFormationTarget::Aws => "aws",
            CloudFormationTarget::Eks => "eks",
        }
    }

    fn deployment_platform(self) -> Platform {
        match self {
            CloudFormationTarget::Aws => Platform::Aws,
            CloudFormationTarget::Eks => Platform::Kubernetes,
        }
    }

    fn base_platform(self) -> Option<Platform> {
        match self {
            CloudFormationTarget::Aws => None,
            CloudFormationTarget::Eks => Some(Platform::Aws),
        }
    }

    fn is_kubernetes(self) -> bool {
        matches!(self, CloudFormationTarget::Eks)
    }
}

/// Setup resources that require subnet IDs cannot use implicit default networking.
/// EKS also requires explicit subnets: this package does not discover the default VPC.
fn restricts_network_mode(stack: &Stack, target: CloudFormationTarget) -> bool {
    target.is_kubernetes() || crate::emitters::aws::helpers::network_mode_names_subnets(stack)
}

/// Generate a CloudFormation template for a stack.
pub fn generate_cloudformation_template(
    stack: &Stack,
    options: CloudFormationOptions<'_>,
) -> Result<CfTemplate> {
    generate_cloudformation_template_with_profile(
        stack,
        options,
        alien_core::SetupConfigurationProfile::Advanced,
    )
}

/// Generate a distinct template with the requested configuration surface.
pub fn generate_cloudformation_template_with_profile(
    stack: &Stack,
    mut options: CloudFormationOptions<'_>,
    profile: alien_core::SetupConfigurationProfile,
) -> Result<CfTemplate> {
    let mut platform_stack = stack.clone();
    alien_core::remove_off_platform_gated_resources(
        &mut platform_stack,
        options.target.deployment_platform(),
        options.stack_settings.compute.as_mut(),
    );
    let stack = &platform_stack;
    let runtime_scale = if options.target.is_kubernetes() {
        HashMap::new()
    } else {
        let mut source_stack = options.source_stack.clone();
        alien_core::remove_off_platform_gated_resources(
            &mut source_stack,
            options.target.deployment_platform(),
            None,
        );
        runtime_compute_scale(&source_stack, options.stack_settings.compute.as_ref())?
    };
    validate_stack_for_cloudformation(stack)?;
    validate_stack_settings(&options.stack_settings)?;
    // A Kubernetes target runs sandboxes as pods behind the chart's NetworkPolicy.
    if !options.target.is_kubernetes() {
        alien_core::sandbox_egress::require_internet_sandbox_gateway(stack)?;
    }
    alien_core::validate_automatic_setup_resources(
        stack,
        options.target.cloud_platform(),
        options.stack_settings.setup_management,
    )?;
    if options.target.is_kubernetes()
        && (matches!(
            options.stack_settings.network,
            Some(NetworkSettings::Create {
                availability_zones: 1,
                ..
            })
        ) || stack.resources().any(|(_, entry)| {
            entry
                .config
                .downcast_ref::<Network>()
                .is_some_and(|network| {
                    matches!(
                        network.settings,
                        NetworkSettings::Create {
                            availability_zones: 1,
                            ..
                        }
                    )
                })
        }))
    {
        return Err(AlienError::new(ErrorData::OperationNotSupported {
            operation: "generate EKS CloudFormation package".to_string(),
            reason: "EKS requires at least two distinct Availability Zones".to_string(),
        }));
    }

    if options.target.is_kubernetes()
        && (matches!(
            options.stack_settings.network,
            Some(NetworkSettings::UseDefault)
        ) || stack.resources().any(|(_, entry)| {
            entry
                .config
                .downcast_ref::<Network>()
                .is_some_and(|network| matches!(network.settings, NetworkSettings::UseDefault))
        }))
    {
        return Err(AlienError::new(ErrorData::OperationNotSupported {
            operation: "generate EKS CloudFormation package".to_string(),
            reason: "CloudFormation EKS requires create-new networking or an existing VPC with explicit subnet IDs; automatic default-VPC discovery is not supported".to_string(),
        }));
    }

    let mut stack_settings = options.stack_settings.clone();
    if options.target.is_kubernetes() {
        // Kubernetes compute pools use existing nodes, not cloud fleet choices.
        if let Some(compute) = stack_settings.compute.as_mut() {
            compute.pools.clear();
            if compute.containers.is_empty() {
                stack_settings.compute = None;
            }
        }
    }
    // A Kubernetes cluster is reconciled by its in-cluster operator (pull); cloud stacks are push.
    stack_settings.deployment_model = deployment_model_for(options.target);
    if stack_settings.network.is_none() {
        stack_settings.network = Network::preflight_settings(stack).or_else(|| {
            // The existing-VPC emitter reads the VPC from parameters, and those are declared from
            // the settings. Terraform declares the matching variables from the stack's network.
            stack
                .resources()
                .find_map(|(_, entry)| entry.config.downcast_ref::<Network>())
                .filter(|network| matches!(network.settings, NetworkSettings::ByoVpcAws { .. }))
                .map(|network| network.settings.clone())
        });
    }
    if options.target.is_kubernetes() && stack_settings.network.is_none() {
        stack_settings.network = Some(NetworkSettings::Create {
            cidr: None,
            availability_zones: 2,
        });
    }

    let names = logical_names(
        stack,
        !matches!(options.registration, RegistrationMode::OutputsFallback),
    )?;
    // CREATE_COMPLETE reads as "the package is installed". For a runtime-provisioned sandbox the
    // image does not exist yet, and the stack description is the one line every console shows.
    // Not on a Kubernetes target: the sandbox is skipped there, so no build follows registration.
    let runtime_sandbox = !options.target.is_kubernetes()
        && stack.resources().any(|(_, entry)| {
            entry.config.resource_type().0.as_ref() == Sandbox::RESOURCE_TYPE.as_ref()
                && entry.lifecycle == ResourceLifecycle::Live
        });
    let mut template = CfTemplate {
        aws_template_format_version: TEMPLATE_VERSION.to_string(),
        description: Some({
            let base = options
                .description
                .clone()
                .unwrap_or_else(|| format!("Application setup stack for {}", stack.id()));
            if runtime_sandbox {
                format!(
                    "{base}. The sandbox image is built after the deployment registers, so a \
                     completed stack does not mean the sandbox can accept sessions yet."
                )
            } else {
                base
            }
        }),
        transform: Vec::new(),
        metadata: IndexMap::new(),
        parameters: IndexMap::new(),
        mappings: IndexMap::new(),
        conditions: IndexMap::new(),
        rules: IndexMap::new(),
        resources: IndexMap::new(),
        outputs: IndexMap::new(),
    };

    if stack
        .resources
        .values()
        .any(|entry| entry.display_name.is_some() || entry.description.is_some())
    {
        template.metadata.insert(
            "ApplicationResources".to_string(),
            json!(stack
                .resources
                .iter()
                .map(|(id, entry)| {
                    let mut metadata = json!({
                        "id": id,
                        "displayName": entry.display_name_or_id(),
                        "type": entry.config.resource_type(),
                        "lifecycle": entry.lifecycle,
                    });
                    if let Some(description) = &entry.description {
                        metadata["description"] = json!(description);
                    }
                    metadata
                })
                .collect::<Vec<_>>()),
        );
    }

    // What a sandbox's own image may do beyond the default grant, in the words the person
    // approving setup reads: the template metadata carries every line, and the description,
    // which every console shows, says where to find them.
    let image_permissions: Vec<serde_json::Value> = stack
        .resources()
        .filter(|_| !options.target.is_kubernetes())
        .filter_map(|(id, entry)| {
            let sandbox = entry.config.downcast_ref::<Sandbox>()?;
            let statements = alien_core::sandbox_image_permissions::approval_statements(sandbox);
            (!statements.is_empty()).then(|| json!({ "sandbox": id, "statements": statements }))
        })
        .collect();
    if !image_permissions.is_empty() {
        if let Some(description) = &mut template.description {
            description.truncate(description.trim_end_matches('.').len());
            description.push_str(
                ". A sandbox image in this application may mount file systems or connect \
                 directly to private services outside the egress gateway and its connection \
                 log; Metadata.SandboxImagePermissions lists each one.",
            );
        }
        template.metadata.insert(
            "SandboxImagePermissions".to_string(),
            json!(image_permissions),
        );
    }

    if !stack.extensions.is_empty() {
        template.metadata.insert(
            "Extensions".to_string(),
            json!(stack
                .extensions
                .iter()
                .map(|extension| {
                    let mut metadata = json!({
                        "name": extension.name,
                        "version": extension.version,
                        "egress": extension.egress,
                    });
                    let identity = stack.resources().find(|(_, entry)| {
                        entry
                            .config
                            .downcast_ref::<alien_core::ServiceAccount>()
                            .is_some_and(|account| {
                                account.extension.as_deref() == Some(&extension.name)
                            })
                    });
                    if let Some((identity_id, _)) = identity {
                        metadata["identity"] = json!(identity_id);
                    }
                    metadata
                })
                .collect::<Vec<_>>()),
        );
    }

    // CloudFormation exposes one DomainName/CertificateArn pair and registers it under the
    // selected public resource. Reject settings it cannot represent instead of moving a
    // configured hostname onto a different workload.
    if let Some(custom_domains) = stack_settings
        .domains
        .as_ref()
        .and_then(|domains| domains.custom_domains.as_ref())
        .filter(|_| !options.target.is_kubernetes())
    {
        if custom_domains.len() > 1 {
            return Err(AlienError::new(ErrorData::OperationNotSupported {
                operation: "generate CloudFormation custom domain settings".to_string(),
                reason: "CloudFormation exposes one DomainName/CertificateArn pair. Configure one custom-domain resource or use Terraform for multiple domains.".to_string(),
            }));
        }
        let public_resources = public_http_resource_ids(stack);
        if let Some(id) = custom_domains
            .keys()
            .find(|id| !public_resources.contains(id))
        {
            return Err(AlienError::new(ErrorData::OperationNotSupported {
                operation: "generate CloudFormation custom domain settings".to_string(),
                reason: format!(
                    "Custom domain resource '{id}' must name a public HTTP resource in this stack."
                ),
            }));
        }
    }
    let supports_custom_domain = stack_supports_custom_domain(stack, options.target);
    let access_only = stack_settings.setup_management != alien_core::SetupManagement::Automatic
        && stack
            .resources
            .values()
            .any(|entry| alien_core::remote_bindings::remote_binding_for_entry(entry).is_some())
        && !stack
            .resources
            .values()
            .any(|entry| entry.lifecycle == ResourceLifecycle::Live);
    let stack_inputs = stack_inputs_for_cloudformation(stack, options.target);

    add_standard_parameters(
        &mut template,
        stack,
        &runtime_scale,
        &stack_settings,
        supports_custom_domain,
        access_only,
        !matches!(options.registration, RegistrationMode::OutputsFallback),
        options.target,
        profile,
    )?;
    add_stack_input_parameters(&mut template, &stack_inputs)?;
    add_supported_region_rule(&mut template, &options.registration);
    if supports_custom_domain {
        add_custom_domain_certificate_rule(&mut template);
    }
    add_replication_region_conditions(&mut template, stack, options.target.deployment_platform());
    if !access_only {
        add_standard_conditions(
            &mut template,
            stack,
            &stack_settings,
            supports_custom_domain,
            options.target,
        );
    }
    add_console_interface_metadata(
        &mut template,
        stack,
        &stack_settings,
        supports_custom_domain,
        &stack_inputs,
        access_only,
        !matches!(options.registration, RegistrationMode::OutputsFallback),
        profile,
    );

    let mut registration_resources: Vec<RegistrationEntry> = Vec::new();
    let mut emitted_resource_ids: IndexMap<String, Vec<String>> = IndexMap::new();
    let mut deployer_secrets_vault_binding: Option<CfExpression> = None;

    if options.target.is_kubernetes() {
        // A database or cache setup creates that an existing cluster could not reach is refused
        // here; one the installer binds to infrastructure it already has is the deployer's.
        alien_core::refuse_unreachable_databases(
            stack,
            &stack_settings,
            Platform::Aws,
            Some("set the stack's network to the cluster's own network"),
            |entry| {
                alien_core::emits_package_scaffolding(
                    entry,
                    stack_settings.setup_management,
                    alien_core::SetupTarget::from_cloud(Platform::Aws, true),
                ) && options
                    .registry
                    .emitter(
                        &entry.config.resource_type(),
                        options.target.cloud_platform(),
                    )
                    .is_some()
            },
        )?;
        alien_core::refuse_declinable_network_extensions(stack, &stack_settings)?;
    }

    for (resource_id, resource) in stack.resources() {
        let resource_type = resource.config.resource_type();
        if !alien_core::emits_package_scaffolding(
            resource,
            stack_settings.setup_management,
            alien_core::SetupTarget::from_cloud(Platform::Aws, options.target.is_kubernetes()),
        ) {
            // The runtime creates this resource after setup, when no one may widen a
            // workload's role, so setup still writes the grants profiles hold on it.
            if resource
                .config
                .downcast_ref::<alien_core::CustomResource>()
                .is_some()
            {
                let ctx = EmitContext {
                    stack,
                    resource,
                    resource_id,
                    platform: options.target.cloud_platform(),
                    targets_kubernetes: options.target.is_kubernetes(),
                    stack_settings: &stack_settings,
                    names: &names,
                    pins: &options.pins,
                };
                let grants = crate::emitters::aws::service_account::custom_resource_grants(&ctx)?;
                let condition = match resource.enabled_when.as_deref() {
                    Some(input_id) if !grants.is_empty() => Some(declare_enabled_condition(
                        &mut template,
                        &stack_inputs,
                        input_id,
                        resource_id,
                    )?),
                    _ => None,
                };
                for mut grant in grants {
                    grant.condition = condition.clone();
                    insert_resource(&mut template, grant)?;
                }
            }
            continue;
        }
        stack.check_setup_format(
            resource_id,
            &resource_type,
            SetupFormat::CloudFormation,
            options.target.cloud_platform(),
        )?;
        let emitter = options
            .registry
            .require(&resource_type, options.target.cloud_platform())?;

        let ctx = EmitContext {
            stack,
            resource,
            resource_id,
            platform: options.target.cloud_platform(),
            targets_kubernetes: options.target.is_kubernetes(),
            stack_settings: &stack_settings,
            names: &names,
            pins: &options.pins,
        };

        let enabled_when = resource.enabled_when.as_deref();
        let declared_condition = if let Some(input_id) = enabled_when {
            // The same policy the compile-time check enforces, re-checked at
            // render time so a caller that skips preflights cannot gate what
            // the policy refuses.
            if let Some(refusal) =
                alien_core::gate_refusal(resource_type.as_ref(), resource_id.as_str())
            {
                return Err(AlienError::new(ErrorData::OperationNotSupported {
                    operation: format!(
                        "enabled() on resource '{resource_id}' of type '{resource_type}'"
                    ),
                    reason: refusal.reason().to_string(),
                }));
            }
            Some(declare_enabled_condition(
                &mut template,
                &stack_inputs,
                input_id,
                resource_id,
            )?)
        } else {
            None
        };

        let mut emitted_resources = emitter.emit_resources_with_registry(&ctx, options.registry)?;
        if resource
            .config
            .downcast_ref::<alien_core::CustomResource>()
            .is_some()
        {
            emitted_resources
                .extend(crate::emitters::aws::service_account::custom_resource_grants(&ctx)?);
        }
        if resource.display_name.is_some() || resource.description.is_some() {
            for emitted in &mut emitted_resources {
                let mut metadata = json!({
                    "id": resource_id,
                    "displayName": resource.display_name_or_id(),
                    "componentType": emitted.resource_type,
                    "lifecycle": resource.lifecycle,
                });
                if let Some(description) = &resource.description {
                    metadata["description"] = json!(description);
                }
                emitted
                    .metadata
                    .insert("ApplicationResource".to_string(), metadata);
            }
        }

        if let Some(condition) = declared_condition {
            for emitted in &mut emitted_resources {
                // A resource carries at most one Condition, so an emitter that
                // already set its own leaves nowhere to put the deployer's gate.
                // Expressing both would need an `Fn::And` over the two, which
                // nothing needs yet — until it does, refuse rather than pick one
                // and create the resource the deployer declined.
                //
                // No shipped emitter reaches this: the ones that set conditions
                // (aws/network.rs, aws/kubernetes_cluster.rs) belong to types
                // the gateability policy refuses, so they fail the check above
                // first.
                if let Some(existing) = &emitted.condition {
                    return Err(AlienError::new(ErrorData::OperationNotSupported {
                        operation: format!("enabled() on resource type '{resource_type}'"),
                        reason: format!(
                            "the CloudFormation emitter for '{resource_type}' already puts \
                             condition '{existing}' on '{}', and a resource can carry only one \
                             condition",
                            emitted.logical_id
                        ),
                    }));
                }
                emitted.condition = Some(condition.clone());
            }
        }
        emitted_resource_ids.insert(
            resource_id.clone(),
            emitted_resources
                .iter()
                .map(|resource| resource.logical_id.clone())
                .collect(),
        );

        for emitted in emitted_resources {
            insert_resource(&mut template, emitted)?;
        }

        if resource_id.as_str() == alien_core::DEPLOYER_SECRETS_VAULT_ID {
            deployer_secrets_vault_binding = emitter.emit_binding_ref(&ctx)?;
        }

        let registration_data = emitter.emit_import_ref(&ctx)?;
        registration_resources.push(RegistrationEntry {
            enabled_when: enabled_when.map(str::to_string),
            entry: CfExpression::object([
                ("id", CfExpression::from(resource_id.as_str())),
                ("type", CfExpression::from(resource_type.as_ref())),
                ("importData", registration_data),
            ]),
        });
    }

    let kubernetes_namespace = if options.target.is_kubernetes() {
        kubernetes_cluster_namespace(stack).map(CfExpression::from)
    } else {
        None
    };

    let management_config = management_config_expression(options.target);
    let stack_settings_value = stack_settings.clone();
    let stack_settings = stack_settings_expression(
        options.target,
        stack,
        &stack_settings,
        kubernetes_namespace.clone(),
        supports_custom_domain,
        access_only,
        profile,
    );
    add_management_external_id_parameter(&mut template);
    apply_management_trust(&mut template, &options.management_trust)?;
    retain_data_network_dependencies(&mut template);
    apply_resource_dependencies(stack, &emitted_resource_ids, &mut template);
    apply_network_iam_dependencies(stack, &emitted_resource_ids, &mut template);
    add_sandbox_gateway_replica_secret(&mut template, stack, options.target);
    add_signing_settings(&mut template, &stack_settings_value, options.target)?;
    consolidate_role_inline_policies(&mut template)?;
    // After consolidation, so the count of managed policies on the management role is final.
    add_management_limits(&mut template, &stack_settings_value, stack)?;
    if stack_settings_value.signing.is_some() {
        refuse_unverifiable_code(&template)?;
    }

    add_deployer_secret_outputs(
        &mut template,
        stack,
        options.target,
        deployer_secrets_vault_binding.as_ref(),
    )?;

    let setup_import_format_version =
        if alien_core::setup_has_daemon_secrets_reader(stack, options.target.is_kubernetes()) {
            alien_core::import::DAEMON_SECRETS_READER_SETUP_IMPORT_FORMAT_VERSION
        } else {
            CURRENT_SETUP_IMPORT_FORMAT_VERSION
        };
    if let Some(service_token) = options.registration.service_token(&mut template)? {
        add_custom_resource(
            &mut template,
            setup_import_format_version,
            service_token.clone(),
            management_config.clone(),
            stack_settings.clone(),
            &options,
            CfExpression::list(
                registration_resources
                    .iter()
                    .map(RegistrationEntry::custom_resource_element),
            ),
            stack_input_values_expression(&stack_inputs),
            options.registration.callback_url(),
        )?;
        // After the registration, so the registration's DependsOn (every
        // resource present when it was added) does not include this one.
        add_setup_started_resource(
            &mut template,
            service_token,
            options.registration.callback_url(),
        )?;
    }

    if options.registration.emits_outputs() {
        add_outputs(
            &mut template,
            setup_import_format_version,
            management_config,
            stack_settings,
            &options,
            &registration_resources,
        )?;
    }

    // Output-only registration still needs a resource for CloudFormation to accept
    // the stack. A handle has no properties and does not wait without a WaitCondition.
    if template.resources.is_empty() {
        insert_resource(
            &mut template,
            CfResource::new(
                "RegistrationHandle".to_string(),
                "AWS::CloudFormation::WaitConditionHandle".to_string(),
            ),
        )?;
    }

    lower_json_strings(&mut template)?;
    validate_role_policy_limits(&template)?;
    validate_acyclic(&template)?;
    prune_unused_replication_input_conditions(&mut template, stack);
    if stack_settings_value.signing.is_some() {
        add_setup_revision(&mut template)?;
    }
    Ok(template)
}

/// Makes a protected stack's registration run again on every setup update. CloudFormation
/// re-runs the registration custom resource only when its properties change, and a signed
/// setup update can change only what the install runs (a new verifier image). So the resource
/// carries `SetupRevision`, the digest of the rest of the template: any other change to the
/// template changes it, and the service hears of the update when it runs.
fn add_setup_revision(template: &mut CfTemplate) -> Result<()> {
    if !template.resources.contains_key(REGISTRATION_RESOURCE) {
        return Ok(());
    }
    let digest = format!(
        "sha256:{}",
        hex::encode(Sha256::digest(to_yaml(template)?.as_bytes()))
    );
    if let Some(registration) = template.resources.get_mut(REGISTRATION_RESOURCE) {
        registration
            .properties
            .insert(SETUP_REVISION.to_string(), CfExpression::from(digest));
    }
    Ok(())
}

fn public_http_resource_ids(stack: &Stack) -> Vec<String> {
    let mut ids: Vec<_> = stack
        .resources()
        .filter_map(|(id, entry)| {
            let public = entry
                .config
                .downcast_ref::<Worker>()
                .is_some_and(|worker| !worker.public_endpoints.is_empty())
                || entry
                    .config
                    .downcast_ref::<Container>()
                    .is_some_and(|container| {
                        container
                            .public_endpoints
                            .iter()
                            .any(|endpoint| endpoint.protocol == ExposeProtocol::Http)
                    })
                || entry.config.downcast_ref::<Daemon>().is_some_and(|daemon| {
                    daemon
                        .public_endpoints
                        .iter()
                        .any(|endpoint| endpoint.protocol == ExposeProtocol::Http)
                });
            public.then(|| id.to_string())
        })
        .collect();
    ids.sort();
    ids
}

fn stack_supports_custom_domain(stack: &Stack, target: CloudFormationTarget) -> bool {
    target.is_kubernetes() || !public_http_resource_ids(stack).is_empty()
}

fn stack_inputs_for_cloudformation(
    stack: &Stack,
    target: CloudFormationTarget,
) -> Vec<StackInputDefinition> {
    stack_inputs_for_platform(stack, target.deployment_platform())
}

/// The inputs that become template parameters on `platform`, with `when` cleared where the
/// controlling input does not apply. Everything that reads an input's parameter (the parameter
/// itself, its conditions, the replication region slots) must start from this one list.
pub(crate) fn stack_inputs_for_platform(
    stack: &Stack,
    platform: alien_core::Platform,
) -> Vec<StackInputDefinition> {
    stack
        .inputs()
        .iter()
        .filter(|input| {
            (input.provided_by.contains(&StackInputProvider::Deployer)
                || input.controls_input(stack.inputs(), |dependent| {
                    dependent.provided_by.contains(&StackInputProvider::Deployer)
                        && dependent.applies_to(platform)
                }))
                // Deployer secrets are written into the customer's own secret
                // store, never passed through the template.
                && !alien_core::is_deployer_secret_input(input)
                && input.applies_to(platform)
        })
        .filter_map(|input| {
            let mut input = input.clone();
            if let Some(condition) = &input.when {
                let controller_applies = stack
                    .inputs()
                    .iter()
                    .find(|reference| reference.id == condition.input)
                    .is_some_and(|reference| reference.applies_to(platform));
                if !controller_applies {
                    if condition.equals {
                        return None;
                    }
                    input.when = None;
                }
            }
            Some(input)
        })
        .collect()
}

/// One output per deployer secret, naming where the deployer writes its value.
///
/// On AWS that is the SSM parameter in the stack's `deployer-secrets` vault. On a
/// Kubernetes target the value is a Secret in the deployment's namespace whose
/// name the operator derives, so the output carries the vault key and the
/// deployment status shows the full name.
fn add_deployer_secret_outputs(
    template: &mut CfTemplate,
    stack: &Stack,
    target: CloudFormationTarget,
    deployer_secrets_vault_binding: Option<&CfExpression>,
) -> Result<()> {
    // Preflights omit this vault when every deployer input retains a stored value.
    if !stack
        .resources
        .contains_key(alien_core::DEPLOYER_SECRETS_VAULT_ID)
    {
        return Ok(());
    }
    let platform = target.deployment_platform();
    let inputs: Vec<&StackInputDefinition> = stack
        .inputs()
        .iter()
        .filter(|input| alien_core::is_deployer_secret_input(input) && input.applies_to(platform))
        .collect();
    if inputs.is_empty() {
        return Ok(());
    }

    let vault_prefix = if target.is_kubernetes() {
        None
    } else {
        let prefix = match deployer_secrets_vault_binding {
            Some(CfExpression::Object(binding)) => binding.get("vaultPrefix").cloned(),
            _ => None,
        };
        Some(prefix.ok_or_else(|| {
            AlienError::new(ErrorData::OperationNotSupported {
                operation: "generate_cloudformation_template".to_string(),
                reason: format!(
                    "deployer secret inputs live in the '{}' vault, which this stack does not \
                     emit; run the stack through preflights so the vault is added",
                    alien_core::DEPLOYER_SECRETS_VAULT_ID
                ),
            })
        })?)
    };

    for input in inputs {
        let vault_key = alien_core::deployer_secret_vault_key(&input.id);
        let output_name = format!("DeployerSecret{}", sanitize_logical_id(&input.id));
        if template.outputs.contains_key(&output_name) {
            return Err(AlienError::new(ErrorData::OperationNotSupported {
                operation: "generate_cloudformation_template".to_string(),
                reason: format!(
                    "stack input '{}' normalizes to CloudFormation output '{output_name}', \
                     which another input already claimed; rename one",
                    input.id
                ),
            }));
        }
        let (description, value) = match &vault_prefix {
            Some(prefix) => (
                format!(
                    "SSM SecureString parameter to write the '{}' value into.",
                    input.label
                ),
                CfExpression::join(
                    "-",
                    CfExpression::list([prefix.clone(), CfExpression::from(vault_key)]),
                ),
            ),
            None => (
                format!(
                    "Secrets vault key for '{}'; the deployment status shows the Kubernetes \
                     Secret to create.",
                    input.label
                ),
                CfExpression::from(vault_key),
            ),
        };
        template
            .outputs
            .insert(output_name, output(&description, value));
    }
    Ok(())
}

fn stack_input_parameter_name(input: &StackInputDefinition) -> String {
    stack_input_parameter_name_for_id(&input.id)
}

/// Parameter name for a stack input id. Shared with the gating helpers, which
/// only know the id.
pub(crate) fn stack_input_parameter_name_for_id(input_id: &str) -> String {
    format!("Input{}", sanitize_logical_id(input_id))
}

fn add_stack_input_parameters(
    template: &mut CfTemplate,
    inputs: &[StackInputDefinition],
) -> Result<()> {
    for input in inputs {
        let parameter_name = stack_input_parameter_name(input);
        // Distinct ids can sanitize to the same logical id (`fooBar` and
        // `foo_bar` both become `InputFooBar`); a silent overwrite would make
        // both inputs — gates and their conditions included — read one
        // parameter.
        if template.parameters.contains_key(&parameter_name) {
            return Err(AlienError::new(ErrorData::OperationNotSupported {
                operation: "generate_cloudformation_template".to_string(),
                reason: format!(
                    "stack input '{}' normalizes to CloudFormation parameter \
                     '{parameter_name}', which another input already claimed; rename one so \
                     every input keeps its own parameter",
                    input.id
                ),
            }));
        }
        if input.kind == StackInputKind::StringList {
            if input.when.is_none() {
                add_list_parameter_condition(template, &parameter_name);
            } else {
                template.conditions.insert(
                    format!("Has{parameter_name}"),
                    CfExpression::not(equals_ref(&parameter_name, "")),
                );
            }
        }
        if let Some(when) = &input.when {
            if stack_input_omits_empty_value(input) && input.kind != StackInputKind::StringList {
                template.conditions.insert(
                    format!("Has{parameter_name}"),
                    CfExpression::not(equals_ref(&parameter_name, "")),
                );
            }
            let controller = stack_input_parameter_name_for_id(&when.input);
            let active = equals_ref(&controller, &when.equals.to_string());
            template
                .conditions
                .insert(format!("{parameter_name}Applies"), active.clone());
            if input.required {
                template.rules.insert(
                    format!("{parameter_name}Required"),
                    CfRule {
                        assertions: vec![CfRuleAssertion {
                            assertion: CfExpression::or([
                                CfExpression::not(active),
                                CfExpression::not(equals_ref(&parameter_name, "")),
                            ]),
                            assert_description: format!(
                                "{} is required when {} is {}.",
                                input.id, when.input, when.equals
                            ),
                        }],
                    },
                );
            }
        }
        template
            .parameters
            .insert(parameter_name, stack_input_parameter(input));
    }
    Ok(())
}

fn stack_input_parameter(input: &StackInputDefinition) -> CfParameter {
    let validation = input.validation.as_ref();
    let mut parameter = CfParameter {
        parameter_type: match input.kind {
            StackInputKind::Number => "Number".to_string(),
            StackInputKind::StringList => "CommaDelimitedList".to_string(),
            StackInputKind::String
            | StackInputKind::Secret
            | StackInputKind::Integer
            | StackInputKind::Boolean
            | StackInputKind::Enum => "String".to_string(),
        },
        description: Some(input.description.clone()),
        default: input.default.as_ref().map(stack_input_default_expression),
        allowed_values: validation
            .and_then(|validation| validation.values.as_ref())
            .map(|values| values.iter().cloned().map(CfExpression::from).collect()),
        allowed_pattern: validation
            .and_then(|validation| validation.pattern.clone())
            .or_else(|| {
                matches!(input.kind, StackInputKind::Integer).then(|| "^-?[0-9]+$".to_string())
            }),
        constraint_description: None,
        min_length: validation.and_then(|validation| validation.min_length),
        max_length: validation.and_then(|validation| validation.max_length),
        min_value: validation
            .and_then(|validation| validation.min.as_deref())
            .map(number_constraint_expression),
        max_value: validation
            .and_then(|validation| validation.max.as_deref())
            .map(number_constraint_expression),
        no_echo: matches!(input.kind, StackInputKind::Secret).then_some(true),
    };

    if matches!(input.kind, StackInputKind::Boolean) {
        parameter.allowed_values = Some(vec![
            CfExpression::from("true"),
            CfExpression::from("false"),
        ]);
    }

    if input.when.is_some() {
        // CloudFormation applies parameter constraints before Rules, even to
        // inactive inputs. The registration endpoint validates active values.
        parameter.parameter_type = "String".into();
        parameter
            .default
            .get_or_insert_with(|| CfExpression::from(""));
        parameter.allowed_values = None;
        parameter.allowed_pattern = None;
        parameter.min_length = None;
        parameter.max_length = None;
        parameter.min_value = None;
        parameter.max_value = None;
    }
    parameter
}

fn number_constraint_expression(value: &str) -> CfExpression {
    value
        .parse::<i64>()
        .map(CfExpression::Integer)
        .or_else(|_| value.parse::<f64>().map(CfExpression::Number))
        .unwrap_or_else(|_| CfExpression::from(value))
}

fn stack_input_default_expression(default: &StackInputDefaultValue) -> CfExpression {
    match default {
        StackInputDefaultValue::String(value) | StackInputDefaultValue::Number(value) => {
            CfExpression::from(value.clone())
        }
        StackInputDefaultValue::Boolean(value) => CfExpression::from(value.to_string()),
        StackInputDefaultValue::StringList(values) => CfExpression::from(values.join(",")),
    }
}

// A blank parameter without an input default represents an unanswered optional input.
// With a text/list default, blank is an explicit empty answer; numeric/boolean kinds cannot
// represent that answer and must omit the placeholder instead.
fn stack_input_omits_empty_value(input: &StackInputDefinition) -> bool {
    !input.required
        && (input.default.is_none()
            || matches!(
                input.kind,
                StackInputKind::Number | StackInputKind::Integer | StackInputKind::Boolean
            ))
}

fn stack_input_values_expression(inputs: &[StackInputDefinition]) -> CfExpression {
    CfExpression::object(
        inputs
            .iter()
            .filter(|input| input.provided_by.contains(&StackInputProvider::Deployer))
            .map(|input| {
                let parameter = stack_input_parameter_name(input);
                let value = if input.kind == StackInputKind::StringList {
                    if input.when.is_none() {
                        list_parameter_value(&parameter)
                    } else {
                        CfExpression::if_(
                            format!("Has{parameter}"),
                            CfExpression::object([(
                                "Fn::Split",
                                CfExpression::list([
                                    CfExpression::from(","),
                                    CfExpression::ref_(&parameter),
                                ]),
                            )]),
                            if stack_input_omits_empty_value(input) {
                                CfExpression::no_value()
                            } else {
                                CfExpression::list(Vec::<CfExpression>::new())
                            },
                        )
                    }
                } else {
                    CfExpression::ref_(&parameter)
                };
                let value = if input.when.is_some() {
                    let value = if stack_input_omits_empty_value(input)
                        && input.kind != StackInputKind::StringList
                    {
                        CfExpression::if_(
                            format!("Has{parameter}"),
                            value,
                            CfExpression::no_value(),
                        )
                    } else {
                        value
                    };
                    CfExpression::if_(
                        format!("{parameter}Applies"),
                        value,
                        CfExpression::no_value(),
                    )
                } else {
                    value
                };
                (input.id.clone(), value)
            }),
    )
}

fn regional_service_token(
    template: &mut CfTemplate,
    lambda_arns_by_region: &IndexMap<String, String>,
) -> Result<CfExpression> {
    if lambda_arns_by_region.is_empty() {
        return Err(AlienError::new(ErrorData::OperationNotSupported {
            operation: "generate_cloudformation_template".to_string(),
            reason: "regional custom resource registration requires at least one region"
                .to_string(),
        }));
    }

    let mut mapping = CfMapping::new();
    for (region, lambda_arn) in lambda_arns_by_region {
        mapping.insert(
            region.clone(),
            indexmap! {
                MAPPING_SERVICE_TOKEN_KEY.to_string() => CfExpression::from(lambda_arn.clone()),
            },
        );
    }
    template.mappings.insert(
        MAPPING_REGIONAL_CUSTOM_RESOURCE_SERVICE_TOKENS.to_string(),
        mapping,
    );

    Ok(CfExpression::find_in_map(
        MAPPING_REGIONAL_CUSTOM_RESOURCE_SERVICE_TOKENS,
        CfExpression::ref_("AWS::Region"),
        MAPPING_SERVICE_TOKEN_KEY,
    ))
}

/// Serialize a CloudFormation template to YAML.
pub fn to_yaml(template: &CfTemplate) -> Result<String> {
    let mut template = template.clone();
    sort_template_metadata(&mut template);

    let yaml = serde_yaml::to_string(&template).map_err(|error| {
        AlienError::new(ErrorData::TemplateSerializationFailed {
            format: "CloudFormation YAML".to_string(),
            reason: error.to_string(),
        })
    })?;

    Ok(quote_yaml_1_1_mode_scalars(&yaml))
}

fn sort_template_metadata(template: &mut CfTemplate) {
    for value in template.metadata.values_mut() {
        sort_json_value(value);
    }
    for resource in template.resources.values_mut() {
        for value in resource.metadata.values_mut() {
            sort_json_value(value);
        }
    }
}

fn sort_json_value(value: &mut Value) {
    match value {
        Value::Array(values) => {
            for value in values {
                sort_json_value(value);
            }
        }
        Value::Object(values) => {
            let mut entries = std::mem::take(values).into_iter().collect::<Vec<_>>();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));

            for (_, value) in &mut entries {
                sort_json_value(value);
            }

            values.extend(entries);
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

fn quote_yaml_1_1_mode_scalars(yaml: &str) -> String {
    let mut quoted = String::with_capacity(yaml.len());
    for line in yaml.lines() {
        let trimmed = line.trim_start();
        let indent = &line[..line.len() - trimmed.len()];
        let replacement = trimmed
            .strip_suffix(": on")
            .map(|key| format!("{key}: \"on\""))
            .or_else(|| {
                trimmed
                    .strip_suffix(": off")
                    .map(|key| format!("{key}: \"off\""))
            })
            .or_else(|| match trimmed {
                "- on" => Some("- \"on\"".to_string()),
                "- off" => Some("- \"off\"".to_string()),
                _ => None,
            });

        if let Some(replacement) = replacement {
            quoted.push_str(indent);
            quoted.push_str(&replacement);
        } else {
            quoted.push_str(line);
        }
        quoted.push('\n');
    }

    if !yaml.ends_with('\n') {
        quoted.pop();
    }

    quoted
}

/// Generate the baseline CloudFormation stack policy.
///
/// Runtime-managed resources are not part of the setup stack, so the baseline
/// policy is equivalent to CloudFormation's behavior when no policy is set.
/// An empty statement list is not valid when supplied through `StackPolicyURL`.
pub fn generate_cloudformation_stack_policy(_stack: &Stack) -> Result<serde_json::Value> {
    Ok(json!({
        "Statement": [{
            "Effect": "Allow",
            "Action": "Update:*",
            "Principal": "*",
            "Resource": "*"
        }]
    }))
}

fn validate_stack_for_cloudformation(stack: &Stack) -> Result<()> {
    for (resource_id, resource) in stack.resources() {
        if let Some(function) = resource.config.downcast_ref::<Worker>() {
            if matches!(function.code, WorkerCode::Source { .. }) {
                return Err(AlienError::new(ErrorData::OperationNotSupported {
                    operation: "generate_cloudformation_template".to_string(),
                    reason: format!(
                        "function '{resource_id}' uses source code; CloudFormation templates require a pre-built image"
                    ),
                }));
            }
        }
    }

    Ok(())
}

fn validate_stack_settings(settings: &StackSettings) -> Result<()> {
    if settings.external_bindings.is_some() {
        return Err(AlienError::new(ErrorData::OperationNotSupported {
            operation: "generate_cloudformation_template".to_string(),
            reason: "CloudFormation templates do not accept external bindings".to_string(),
        }));
    }

    if matches!(
        settings.network,
        Some(NetworkSettings::ByoVpcGcp { .. } | NetworkSettings::ByoVnetAzure { .. })
    ) {
        return Err(AlienError::new(ErrorData::OperationNotSupported {
            operation: "generate_cloudformation_template".to_string(),
            reason: "CloudFormation templates support only AWS network settings".to_string(),
        }));
    }

    Ok(())
}

fn logical_names(stack: &Stack, has_registration: bool) -> Result<IndexMap<String, String>> {
    let mut names = IndexMap::new();
    let mut used = HashSet::new();
    if has_registration {
        used.extend([
            "DeploymentRegistration".to_string(),
            "DeploymentSetupStarted".to_string(),
        ]);
    }

    for (resource_id, resource) in stack.resources() {
        let mut base = sanitize_logical_id(resource.config.id());
        if base.is_empty() {
            base = sanitize_logical_id(resource_id);
        }

        let mut candidate = base.clone();
        let mut suffix = 2usize;
        while used.contains(&candidate) {
            candidate = format!("{base}{suffix}");
            suffix += 1;
        }

        used.insert(candidate.clone());
        names.insert(resource_id.clone(), candidate);
    }

    Ok(names)
}

fn sanitize_logical_id(input: &str) -> String {
    let mut out = String::new();
    let mut capitalize_next = true;

    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            if capitalize_next {
                out.push(ch.to_ascii_uppercase());
                capitalize_next = false;
            } else {
                out.push(ch);
            }
        } else {
            capitalize_next = true;
        }
    }

    if out
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_digit())
    {
        out.insert_str(0, "Resource");
    }

    out
}

/// Declares the condition a gated resource renders under, once per gating input.
///
/// Boolean stack inputs reach CloudFormation as string parameters constrained to
/// `"true"` / `"false"`, so the gate is an equality test against `"true"`.
///
/// The "input is declared" and "input is boolean" rules below are also enforced
/// by `ResourceEnabledValidCheck`, repeated here on purpose: a caller that
/// renders without running preflights must not get a template that silently
/// drops the gate.
fn declare_enabled_condition(
    template: &mut CfTemplate,
    stack_inputs: &[StackInputDefinition],
    input_id: &str,
    resource_id: &str,
) -> Result<String> {
    let condition_name = enabled::condition_name(input_id);
    if template.conditions.contains_key(&condition_name) {
        // A sibling resource on the same gate already validated the input
        // and declared the condition.
        return Ok(condition_name);
    }

    let input = alien_core::find_boolean_gate_input(stack_inputs, input_id).map_err(|issue| {
        AlienError::new(ErrorData::OperationNotSupported {
            operation: format!("enabled('{input_id}')"),
            reason: match issue {
                alien_core::GateInputIssue::Undeclared => format!(
                    "resource '{resource_id}' is gated on stack input '{input_id}', which this \
                     template never asks the deployer for"
                ),
                alien_core::GateInputIssue::NotBoolean(kind) => format!(
                    "resource '{resource_id}' is gated on stack input '{input_id}', which is a \
                     {kind:?} input rather than a boolean"
                ),
            },
        })
    })?;

    template.conditions.insert(
        condition_name.clone(),
        equals_ref(&stack_input_parameter_name(input), "true"),
    );
    Ok(condition_name)
}

fn insert_resource(template: &mut CfTemplate, resource: CfResource) -> Result<()> {
    if template.resources.contains_key(&resource.logical_id) {
        return Err(AlienError::new(ErrorData::GenericError {
            message: format!(
                "duplicate CloudFormation logical id '{}'",
                resource.logical_id
            ),
        }));
    }

    template
        .resources
        .insert(resource.logical_id.clone(), resource);
    Ok(())
}

/// Preserve the network objects referenced by retained data resources. Only physical
/// references count: ordering edges to IAM must not keep application access alive.
/// NAT gateways, routes, workload groups and grants are not data dependencies.
fn retain_data_network_dependencies(template: &mut CfTemplate) {
    loop {
        let dependencies: Vec<String> = template
            .resources
            .iter()
            .filter(|(_, resource)| {
                matches!(
                    resource.resource_type.as_str(),
                    "AWS::EC2::VPC" | "AWS::EC2::Subnet"
                ) && resource.deletion_policy.as_deref() != Some("RetainExceptOnCreate")
            })
            .filter(|(id, _)| {
                template.resources.values().any(|resource| {
                    matches!(
                        resource.deletion_policy.as_deref(),
                        Some("Retain" | "RetainExceptOnCreate")
                    ) && resource
                        .properties
                        .values()
                        .any(|value| expression_references(value, id))
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        if dependencies.is_empty() {
            break;
        }
        for id in dependencies {
            if let Some(resource) = template.resources.get_mut(&id) {
                resource.retain_data();
            }
        }
    }
}

/// Lambda deletes a worker's Hyperplane ENI with the function's execution
/// role and its permissions. If those are deleted first, the ENI stays and the
/// private subnets and security group it sits in can never be deleted. The
/// created network's private subnets and security group therefore depend on
/// the roles of the Lambda resources that place ENIs in it (a Worker's profile role,
/// a VPC function's `Role`, a network connector's `OperatorRole`) and the policies attached to
/// those roles, so CloudFormation deletes those last. A stack without such a
/// resource gets no edges. Skipped: conditional IAM resources (`DependsOn`
/// cannot name a resource whose condition is false) and IAM resources that
/// already depend on the network, such as an IRSA role trusting a cluster
/// placed in it.
fn apply_network_iam_dependencies(
    stack: &Stack,
    emitted_resource_ids: &IndexMap<String, Vec<String>>,
    template: &mut CfTemplate,
) {
    const IAM_TYPES: [&str; 3] = [
        "AWS::IAM::Role",
        "AWS::IAM::Policy",
        "AWS::IAM::ManagedPolicy",
    ];
    let Some(network_id) = stack
        .resources()
        .find_map(|(id, entry)| entry.config.downcast_ref::<Network>().map(|_| id))
    else {
        return;
    };
    let targets: Vec<String> = emitted_resource_ids
        .get(network_id)
        .into_iter()
        .flatten()
        .filter(|logical_id| {
            template.resources.get(*logical_id).is_some_and(|resource| {
                match resource.resource_type.as_str() {
                    "AWS::EC2::Subnet" => logical_id.contains("PrivateSubnet"),
                    "AWS::EC2::SecurityGroup" => true,
                    _ => false,
                }
            })
        })
        .cloned()
        .collect();
    if targets.is_empty() {
        return;
    }

    let logical_ids: Vec<&String> = template.resources.keys().collect();
    let direct_dependencies: IndexMap<&String, Vec<&String>> = template
        .resources
        .iter()
        .map(|(logical_id, resource)| {
            let dependencies = logical_ids
                .iter()
                .copied()
                .filter(|other| {
                    *other != logical_id
                        && (resource.depends_on.contains(other)
                            || resource
                                .properties
                                .values()
                                .any(|expression| expression_references(expression, other)))
                })
                .collect();
            (logical_id, dependencies)
        })
        .collect();
    let reaches_target = |start: &String| -> bool {
        let mut pending = vec![start];
        let mut seen = std::collections::HashSet::new();
        while let Some(logical_id) = pending.pop() {
            if !seen.insert(logical_id) {
                continue;
            }
            if targets.contains(logical_id) {
                return true;
            }
            pending.extend(
                direct_dependencies
                    .get(logical_id)
                    .into_iter()
                    .flatten()
                    .copied(),
            );
        }
        false
    };
    // A Live Worker is not in this template (it is created after setup), but its Lambda
    // places ENIs in the network with its profile's service account role, which is.
    let worker_profile_roles: Vec<String> = stack
        .resources()
        .filter_map(|(_, entry)| entry.config.downcast_ref::<Worker>())
        .flat_map(|worker| {
            emitted_resource_ids
                .get(&format!("{}-sa", worker.permissions))
                .into_iter()
                .flatten()
                .filter(|logical_id| logical_id.ends_with("Role"))
                .cloned()
                .collect::<Vec<_>>()
        })
        .collect();
    let eni_role_ids = eni_holder_role_ids(template, &worker_profile_roles);
    let iam_logical_ids: Vec<String> = template
        .resources
        .iter()
        .filter(|(logical_id, resource)| {
            IAM_TYPES.contains(&resource.resource_type.as_str())
                && resource.condition.is_none()
                && eni_role_ids.contains(*logical_id)
                && !reaches_target(logical_id)
        })
        .map(|(logical_id, _)| logical_id.clone())
        .collect();

    for target in &targets {
        let Some(resource) = template.resources.get_mut(target) else {
            continue;
        };
        for logical_id in &iam_logical_ids {
            if !resource.depends_on.contains(logical_id) {
                resource.depends_on.push(logical_id.clone());
            }
        }
    }
}

/// The IAM resources Lambda needs alive while it deletes the network interfaces it placed in
/// the stack's network: the role of each Worker's profile (Live Workers are created after
/// setup, so the stack names them, not the template), VPC function or network connector, and every policy
/// attached to one of those roles (an inline or managed policy naming it in `Roles`, or a
/// managed policy the role lists in `ManagedPolicyArns`).
fn eni_holder_role_ids(
    template: &CfTemplate,
    worker_profile_roles: &[String],
) -> std::collections::HashSet<String> {
    let roles: Vec<&String> = template
        .resources
        .iter()
        .filter(|(_, resource)| resource.resource_type == "AWS::IAM::Role")
        .map(|(logical_id, _)| logical_id)
        .collect();
    let mut needed: std::collections::HashSet<String> = worker_profile_roles
        .iter()
        .filter(|role| roles.contains(role))
        .cloned()
        .collect();
    for resource in template.resources.values() {
        let role_property = match resource.resource_type.as_str() {
            "AWS::Lambda::Function" if resource.properties.contains_key("VpcConfig") => "Role",
            "AWS::Lambda::NetworkConnector" => "OperatorRole",
            _ => continue,
        };
        let Some(expression) = resource.properties.get(role_property) else {
            continue;
        };
        for role in &roles {
            if expression_references(expression, role) {
                needed.insert((*role).clone());
            }
        }
    }
    let role_ids: Vec<String> = needed.iter().cloned().collect();
    for (logical_id, resource) in &template.resources {
        let attached_by_policy = matches!(
            resource.resource_type.as_str(),
            "AWS::IAM::Policy" | "AWS::IAM::ManagedPolicy"
        ) && resource.properties.get("Roles").is_some_and(|roles| {
            role_ids
                .iter()
                .any(|role| expression_references(roles, role))
        });
        if attached_by_policy {
            needed.insert(logical_id.clone());
        }
        if resource.resource_type == "AWS::IAM::Role" && role_ids.contains(logical_id) {
            if let Some(managed) = resource.properties.get("ManagedPolicyArns") {
                for (other_id, other) in &template.resources {
                    if other.resource_type == "AWS::IAM::ManagedPolicy"
                        && expression_references(managed, other_id)
                    {
                        needed.insert(other_id.clone());
                    }
                }
            }
        }
    }
    needed
}

fn apply_resource_dependencies(
    stack: &Stack,
    emitted_resource_ids: &IndexMap<String, Vec<String>>,
    template: &mut CfTemplate,
) {
    // Executor dependencies require the management identity, not all its grants.
    // Grants can reference physical resources whose identities depend on management;
    // waiting for those policies here would create a cycle through the boundary.
    let dependency_targets: IndexMap<String, Vec<String>> = emitted_resource_ids
        .iter()
        .map(|(resource_id, logical_ids)| {
            let targets = logical_ids
                .iter()
                .filter(|logical_id| {
                    template.resources.get(*logical_id).is_some_and(|resource| {
                        resource.condition.is_none()
                            && !(stack.resources.get(resource_id).is_some_and(|entry| {
                                entry.config.resource_type() == RemoteStackManagement::RESOURCE_TYPE
                            }) && resource.resource_type.starts_with("AWS::IAM::")
                                && resource.resource_type != "AWS::IAM::Role")
                    })
                })
                .cloned()
                .collect();
            (resource_id.clone(), targets)
        })
        .collect();
    for (resource_id, entry) in stack.resources() {
        let Some(resource_logical_ids) = emitted_resource_ids.get(resource_id) else {
            continue;
        };

        let mut depends_on = Vec::new();
        for dependency in &entry.dependencies {
            if dependency.id() == resource_id {
                continue;
            }
            // The resource-specific grant already depends on both the bindings identity and the
            // physical resource. The executor edge exists so direct setup attaches that grant only
            // after identity creation; it should not make generated physical resources wait on the
            // identity itself.
            if stack
                .resources
                .get(dependency.id())
                .is_some_and(|entry| entry.config.downcast_ref::<RemoteBindings>().is_some())
            {
                continue;
            }
            // Volume grants reference the key and node roles themselves. The executor
            // dependency orders cluster completion, but applying it to the roles can
            // cycle through a workload identity that is also allowed to use the key.
            if dependency.resource_type() == &Key::RESOURCE_TYPE
                && entry.config.downcast_ref::<ComputeCluster>().is_some()
                && stack.resources().any(|(_, entry)| {
                    entry
                        .config
                        .downcast_ref::<Container>()
                        .is_some_and(|container| {
                            container.cluster.as_deref() == Some(resource_id.as_str())
                                && container
                                    .persistent_storage
                                    .as_ref()
                                    .and_then(|storage| storage.encryption_key.as_ref())
                                    == Some(dependency)
                        })
                })
            {
                continue;
            }
            // Node grants reference both the role and Storage in their own policy. The
            // executor edge orders cluster completion, not creation of every fragment:
            // stamping it onto the role can cycle through a workload identity. Explicit
            // edges to the same target have no separate origin and retain this ordering
            // through the policy's actual references.
            if dependency.resource_type() == &Storage::RESOURCE_TYPE
                && stack.resources.get(dependency.id()).is_some_and(|target| {
                    target
                        .config
                        .downcast_ref::<Storage>()
                        .is_some_and(|storage| storage.id == dependency.id())
                })
                && entry
                    .config
                    .downcast_ref::<ComputeCluster>()
                    .and_then(|cluster| cluster.node_permissions.as_ref())
                    .and_then(|profile| profile.0.get(dependency.id()))
                    .is_some_and(|references| !references.is_empty())
            {
                continue;
            }
            let targets = dependency_targets.get(dependency.id());
            if let Some(targets) = targets {
                for target in targets {
                    if !depends_on.contains(target) {
                        depends_on.push(target.clone());
                    }
                }
            }
        }

        if depends_on.is_empty() {
            continue;
        }

        for logical_id in resource_logical_ids {
            let Some(resource) = template.resources.get_mut(logical_id) else {
                continue;
            };
            for dependency in &depends_on {
                if !resource.depends_on.contains(dependency) {
                    resource.depends_on.push(dependency.clone());
                }
            }
        }
    }
}

fn add_standard_parameters(
    template: &mut CfTemplate,
    stack: &Stack,
    runtime_scale: &HashMap<String, CapacityGroupScalePolicy>,
    settings: &StackSettings,
    supports_custom_domain: bool,
    bindings_only: bool,
    uses_custom_registration: bool,
    target: CloudFormationTarget,
    profile: alien_core::SetupConfigurationProfile,
) -> Result<()> {
    if uses_custom_registration {
        template.parameters.insert(
            PARAM_TOKEN.to_string(),
            string_parameter(
                "Install token from the application setup page.",
                None,
                None,
                true,
            ),
        );
    }
    template.parameters.insert(
        PARAM_MANAGING_ROLE_ARN.to_string(),
        text_parameter(
            "ARN of the management identity allowed to assume setup-created roles.",
            (!bindings_only).then(String::new),
        ),
    );
    if bindings_only {
        return Ok(());
    }
    template.parameters.insert(
        PARAM_MANAGING_ACCOUNT_ID.to_string(),
        string_parameter(
            "AWS account ID for the management account that hosts application container images.",
            Some(String::new()),
            None,
            false,
        ),
    );

    add_network_parameters(template, stack, settings.network.as_ref(), target);
    if selects_zones_for_machines(stack, settings, target) {
        template.parameters.insert(
            machine_availability_zones::PARAMETER.to_string(),
            string_parameter(
                "Only used with create-new. true: the new VPC takes only zones that offer the \
                 machines selected when it first takes each zone; a machine changed later is not \
                 checked against zones already taken. \
                 Set it when the stack is created and never change it: a later change can make \
                 CloudFormation replace the stack's subnets in other zones, which fails.",
                Some("false".to_string()),
                Some(vec![
                    CfExpression::from("false"),
                    CfExpression::from("true"),
                ]),
                false,
            ),
        );
    }
    if !target.is_kubernetes()
        && alien_core::sandbox_egress::stack_declares_image_connections(stack)
    {
        // A sandbox image's direct connections resolve to the address range of the VPC setup
        // creates; an existing or default VPC has no range this template can read.
        template.rules.insert(
            RULE_SANDBOX_IMAGE_CONNECTIONS_NETWORK.to_string(),
            CfRule {
                assertions: vec![CfRuleAssertion {
                    assertion: equals_ref(PARAM_NETWORK_MODE, "create-new"),
                    assert_description: "This application's sandbox image connects directly to \
                                         private services inside the VPC setup creates. Choose \
                                         NetworkMode create-new."
                        .to_string(),
                }],
            },
        );
    }
    add_container_resource_parameters(template, stack, settings.compute.as_ref())?;
    if !target.is_kubernetes() {
        add_compute_parameters(template, stack, runtime_scale, settings.compute.as_ref())?;
    }

    if supports_custom_domain {
        let domain_defaults = DomainParameterDefaults::from_settings(settings.domains.as_ref());
        if !target.is_kubernetes() && public_http_resource_ids(stack).len() > 1 {
            let ids = public_http_resource_ids(stack);
            let default = domain_defaults
                .resource_id
                .as_ref()
                .cloned()
                .unwrap_or_else(|| ids[0].clone());
            template.parameters.insert(
                PARAM_DOMAIN_RESOURCE.to_string(),
                string_parameter(
                    "Public HTTP resource that will use DomainName and CertificateArn.",
                    Some(default),
                    Some(ids.into_iter().map(CfExpression::from).collect()),
                    false,
                ),
            );
        }
        template.parameters.insert(
            PARAM_DOMAIN_NAME.to_string(),
            text_parameter(
                "Optional custom domain. Leave unset to use the deployment-managed endpoint.",
                Some(domain_defaults.domain_name.unwrap_or_default()),
            ),
        );
        template.parameters.insert(
            PARAM_HOSTED_ZONE_ID.to_string(),
            string_parameter(
                "Route 53 hosted zone ID for the custom domain. Not needed for the auto-generated domain.",
                Some(String::new()),
                None,
                false,
            ),
        );
        template.parameters.insert(
            PARAM_CERTIFICATE_ARN.to_string(),
            CfParameter {
                allowed_pattern: Some(CERTIFICATE_ARN_PATTERN.to_string()),
                constraint_description: Some("must be empty or an ACM certificate ARN".to_string()),
                ..string_parameter(
                    "ACM certificate ARN for the custom domain. Required when DomainName is set.",
                    Some(domain_defaults.certificate_arn.unwrap_or_default()),
                    None,
                    false,
                )
            },
        );
    }

    template.parameters.insert(
        PARAM_ENDPOINT_ACCESS.to_string(),
        string_parameter(
            "Who can reach this deployment's endpoints. Private access requires AWS managed containers and cannot change after setup.",
            Some(settings.endpoint_access.as_str().to_string()),
            Some(vec![CfExpression::from("internet"), CfExpression::from("private")]),
            false,
        ),
    );
    if profile == alien_core::SetupConfigurationProfile::Advanced {
        template.parameters.insert(
            PARAM_UPDATES_MODE.to_string(),
            string_parameter(
                "How updates are applied after setup registration.",
                Some(updates_mode(settings.updates).to_string()),
                Some(vec![
                    CfExpression::from("auto"),
                    CfExpression::from("approval-required"),
                ]),
                false,
            ),
        );
        template.parameters.insert(
            PARAM_TELEMETRY_MODE.to_string(),
            string_parameter(
                "Telemetry collection behavior.",
                Some(telemetry_mode(settings.telemetry).to_string()),
                Some(vec![CfExpression::from(telemetry_mode(settings.telemetry))]),
                false,
            ),
        );
        template.parameters.insert(
            PARAM_HEARTBEATS_MODE.to_string(),
            string_parameter(
                "Heartbeat health-check behavior.",
                Some(heartbeats_mode(settings.heartbeats).to_string()),
                Some(vec![CfExpression::from("off"), CfExpression::from("on")]),
                false,
            ),
        );
    }
    Ok(())
}

/// Setup generates the sandbox gateway's replica secret in the customer account, so no vendor
/// identity ever writes or reads its value: only the gateway's role may read it, and the
/// management role is denied. The secret goes with the stack.
fn add_sandbox_gateway_replica_secret(
    template: &mut CfTemplate,
    stack: &Stack,
    target: CloudFormationTarget,
) {
    if target.is_kubernetes() || !alien_core::sandbox_egress::has_sandbox_gateway(stack) {
        return;
    }
    let mut secret = CfResource::new(
        "SandboxEgressReplicaSecret".to_string(),
        "AWS::SecretsManager::Secret".to_string(),
    );
    secret.properties.insert(
        "Name".to_string(),
        CfExpression::sub(format!(
            "${{AWS::StackName}}-{}",
            alien_core::sandbox_egress::SANDBOX_EGRESS_REPLICA_SECRET
        )),
    );
    secret.properties.insert(
        "Description".to_string(),
        CfExpression::from("Sandbox egress gateway replica secret, readable only by the gateway"),
    );
    secret.properties.insert(
        "GenerateSecretString".to_string(),
        CfExpression::object([
            ("PasswordLength", CfExpression::from(64u32)),
            ("ExcludePunctuation", CfExpression::from(true)),
        ]),
    );
    template.resources.insert(secret.logical_id.clone(), secret);
}

/// Template parameter that shows a protected install's signing fingerprint. It allows exactly
/// one value, so a Quick-create link can't change it.
pub const SIGNING_FINGERPRINT_PARAMETER: &str = "SigningFingerprint";
/// Logical IDs of the parameters that hold a protected install's signing settings and ledger.
const SIGNING_SETTINGS_ID: &str = "SigningFingerprintParameter";
const SIGNING_LEDGER_ID: &str = "SigningStateParameter";
/// Largest value a Standard-tier SSM parameter holds.
const SSM_STANDARD_VALUE_MAX: usize = 4096;

/// Writes a protected install's signing settings and its ledger: setup alone writes the
/// settings. They live under `/signed/`, which no management grant on `<prefix>-*` reaches.
/// The fingerprint and channel are literals, so the template's digest pins them; the
/// `SigningFingerprint` parameter only shows the fingerprint to whoever creates the stack.
fn add_signing_settings(
    template: &mut CfTemplate,
    settings: &StackSettings,
    target: CloudFormationTarget,
) -> Result<()> {
    let Some(signing) = &settings.signing else {
        return Ok(());
    };
    if target.is_kubernetes() {
        return Err(AlienError::new(ErrorData::OperationNotSupported {
            operation: "protect a Kubernetes install through CloudFormation".to_string(),
            reason: "On Kubernetes the chart's signing values hold the settings; install the chart with them".to_string(),
        }));
    }
    let prefix = "${AWS::StackName}";
    // Check the fingerprint and channel; the prefix is the stack name, substituted by
    // CloudFormation.
    let mut signing_settings = signing.settings("stack")?;
    signing_settings.prefix = prefix.to_string();

    template.parameters.insert(
        SIGNING_FINGERPRINT_PARAMETER.to_string(),
        CfParameter {
            parameter_type: "String".to_string(),
            description: Some(
                "Only software and settings signed with the vendor's keys run in this stack. Before creating it, check that this matches the fingerprint on the vendor's security page."
                    .to_string(),
            ),
            default: Some(CfExpression::from(signing.fingerprint.as_str())),
            allowed_values: Some(vec![CfExpression::from(signing.fingerprint.as_str())]),
            allowed_pattern: None,
            constraint_description: Some(
                "This template runs only software signed with one fingerprint; it can't be changed."
                    .to_string(),
            ),
            min_length: None,
            max_length: None,
            min_value: None,
            max_value: None,
            no_echo: None,
        },
    );
    // The console shows the fingerprint first, under its own heading, so whoever creates the
    // stack sees what it pins.
    let missing_interface = || {
        AlienError::new(ErrorData::TemplateSerializationFailed {
            format: "CloudFormation".to_string(),
            reason: "the template has no parameter groups to show the signing fingerprint in"
                .to_string(),
        })
    };
    let interface = template
        .metadata
        .get_mut("AWS::CloudFormation::Interface")
        .ok_or_else(missing_interface)?;
    let Some(Value::Array(groups)) = interface.get_mut("ParameterGroups") else {
        return Err(missing_interface());
    };
    groups.insert(
        0,
        json!({
            "Label": { "default": "Release signing" },
            "Parameters": [SIGNING_FINGERPRINT_PARAMETER],
        }),
    );
    let Some(Value::Object(labels)) = interface.get_mut("ParameterLabels") else {
        return Err(missing_interface());
    };
    labels.insert(
        SIGNING_FINGERPRINT_PARAMETER.to_string(),
        json!({ "default": "Signing fingerprint" }),
    );
    template.outputs.insert(
        SIGNING_FINGERPRINT_PARAMETER.to_string(),
        output(
            "Compare with the vendor's security page.",
            CfExpression::from(alien_signing::display_fingerprint(&signing.fingerprint)),
        ),
    );

    for (id, name, tier, value, description) in [
        (
            SIGNING_SETTINGS_ID,
            alien_signing::settings::names::aws_settings(prefix),
            "Standard",
            // The parameter allows only the pinned fingerprint, so this is the same value.
            signing_settings.to_json().replace(
                &signing.fingerprint,
                &format!("${{{SIGNING_FINGERPRINT_PARAMETER}}}"),
            ),
            "Software must be signed with these keys to run here. The vendor's access can't change this value; your administrators can.",
        ),
        (
            SIGNING_LEDGER_ID,
            alien_signing::settings::names::aws_ledger(prefix),
            "Standard",
            alien_signing::Ledger::new(prefix).to_json(),
            "What this stack has already accepted, so older software can't be sent to new machines. Only the verifier and the stack's machines update it.",
        ),
    ] {
        // Standard parameters hold 4 KB. A stack name is at most 128 characters.
        if value.replace(prefix, &"x".repeat(128)).len() > SSM_STANDARD_VALUE_MAX {
            return Err(AlienError::new(ErrorData::TemplateSerializationFailed {
                format: "CloudFormation".to_string(),
                reason: format!("the value of {id} could pass SSM's {SSM_STANDARD_VALUE_MAX} bytes"),
            }));
        }
        let mut parameter = CfResource::new(id.to_string(), "AWS::SSM::Parameter".to_string());
        parameter
            .properties
            .insert("Name".to_string(), CfExpression::sub(name));
        parameter
            .properties
            .insert("Type".to_string(), CfExpression::from("String"));
        parameter
            .properties
            .insert("Tier".to_string(), CfExpression::from(tier));
        parameter
            .properties
            .insert("Description".to_string(), CfExpression::from(description));
        parameter
            .properties
            .insert("Value".to_string(), CfExpression::sub(value));
        insert_resource(template, parameter)?;
    }
    Ok(())
}

/// Logical ID of the limits on a protected install's management role.
const MANAGEMENT_LIMITS_ID: &str = "ManagementLimits";

/// Adds the limits on a protected install's management role, `<prefix>-management-limits`:
/// only the stack changes what the install trusts, only its verifier changes what runs, and
/// machines boot only the publisher's images.
fn add_management_limits(
    template: &mut CfTemplate,
    settings: &StackSettings,
    stack: &Stack,
) -> Result<()> {
    if settings.signing.is_none() {
        return Ok(());
    }
    let prefix = "${AWS::StackName}";
    let account = "${AWS::AccountId}";
    let region = "${AWS::Region}";
    let verifier_name = alien_permissions::generators::signing_limits::aws_verifier_name(prefix);
    let Some(management_role) = management_role_id(template) else {
        return Ok(());
    };
    let attached = template
        .resources
        .values()
        .filter(|resource| {
            resource.resource_type == "AWS::IAM::ManagedPolicy"
                && resource.properties.get("Roles").is_some_and(|roles| {
                    matches!(roles, CfExpression::List(roles)
                        if roles.contains(&CfExpression::ref_(&management_role)))
                })
        })
        .count();
    if attached + 1 > crate::inline_policy::IAM_MANAGED_POLICIES_PER_ROLE {
        return Err(AlienError::new(ErrorData::OperationNotSupported {
            operation: "render a protected AWS setup".to_string(),
            reason: format!(
                "the management role already has {attached} managed policies; the limits would pass IAM's {} per role",
                crate::inline_policy::IAM_MANAGED_POLICIES_PER_ROLE
            ),
        }));
    }
    let mut limits = CfResource::new(
        MANAGEMENT_LIMITS_ID.to_string(),
        "AWS::IAM::ManagedPolicy".to_string(),
    );
    limits.properties.insert(
        "ManagedPolicyName".to_string(),
        CfExpression::sub(
            alien_permissions::generators::signing_limits::aws_management_limits_name(prefix),
        ),
    );
    limits.properties.insert(
        "Description".to_string(),
        CfExpression::sub(format!(
            "Limits that hold even if another policy grants more: only this stack changes what the install trusts; only {verifier_name} changes what runs; machines boot only the publisher's images."
        )),
    );
    limits.properties.insert(
        "PolicyDocument".to_string(),
        crate::emitters::aws::helpers::sub_json(
            alien_permissions::generators::signing_limits::aws_management_limits(
                prefix,
                account,
                region,
                &stack.application_vault_ids(),
            ),
        ),
    );
    limits.properties.insert(
        "Roles".to_string(),
        CfExpression::list([CfExpression::ref_(management_role)]),
    );
    insert_resource(template, limits)
}

/// A protected template must say everything it runs, so its digest covers it: no transforms
/// or nested stacks (their content lives elsewhere), no function or layer code from S3, and
/// images only by digest.
fn refuse_unverifiable_code(template: &CfTemplate) -> Result<()> {
    let refuse = |what: String| {
        Err(AlienError::new(ErrorData::OperationNotSupported {
            operation: "render a protected setup template".to_string(),
            reason: format!("{what}; a signed template must contain everything it runs"),
        }))
    };
    if !template.transform.is_empty() {
        return refuse(format!("it uses the transforms {:?}", template.transform));
    }
    for (id, resource) in &template.resources {
        let kind = resource.resource_type.as_str();
        if kind == "AWS::CloudFormation::Stack" || kind.starts_with("AWS::Serverless::") {
            return refuse(format!("resource '{id}' is a {kind}"));
        }
        let code = match kind {
            "AWS::Lambda::Function" => resource.properties.get("Code"),
            "AWS::Lambda::LayerVersion" => resource.properties.get("Content"),
            _ => None,
        };
        let Some(CfExpression::Object(code)) = code else {
            continue;
        };
        if let Some(key) = code.keys().find(|key| key.starts_with("S3")) {
            return refuse(format!("resource '{id}' takes its code from {key}"));
        }
        if let Some(image) = code.get("ImageUri") {
            let text = match image {
                CfExpression::String(text) => Some(text.as_str()),
                CfExpression::Object(fields) => match fields.get("Fn::Sub") {
                    Some(CfExpression::String(text)) => Some(text.as_str()),
                    _ => None,
                },
                _ => None,
            };
            if !text.is_some_and(|text| text.contains("@sha256:")) {
                return refuse(format!(
                    "resource '{id}' runs an image not pinned by digest"
                ));
            }
        }
    }
    Ok(())
}

/// The logical ID of the role named `<prefix>-management`, if the template creates it.
fn management_role_id(template: &CfTemplate) -> Option<String> {
    template
        .resources
        .iter()
        .find(|(_, resource)| {
            resource.resource_type == "AWS::IAM::Role"
                && resource.properties.get("RoleName")
                    == Some(&CfExpression::sub("${AWS::StackName}-management"))
        })
        .map(|(id, _)| id.clone())
}

fn add_network_parameters(
    template: &mut CfTemplate,
    stack: &Stack,
    network: Option<&NetworkSettings>,
    target: CloudFormationTarget,
) {
    if !target.is_kubernetes() && alien_core::sandbox_egress::has_sandbox_gateway(stack) {
        for (name, description) in [
            ("SandboxSubnetIds", "Only used with use-existing. Dedicated sandbox connector subnets with no default route; at least two availability zones."),
            ("SandboxGatewaySubnetIds", "Only used with use-existing. Two or three dedicated gateway subnets, with only local routes and a default route through the deployment NAT."),
            ("SandboxGatewaySubnetCidrs", "Only used with use-existing. Exact IPv4 CIDRs of SandboxGatewaySubnetIds, in the same order. Used for connector security-group destinations; the deployment controller verifies them against EC2 before enabling internet sandboxes."),
        ] {
            // A create-new install does not use these inputs. The CIDR placeholders
            // grant no reachable destination; a BYO install must replace them with its
            // exact subnet CIDRs or controller verification refuses to publish access.
            let defaults = if name == "SandboxGatewaySubnetCidrs" {
                vec![alien_core::sandbox_egress::LOOPBACK_ONLY_CIDR.to_string(); 2]
            } else {
                vec![]
            };
            template.parameters.insert(name.to_string(), comma_list_parameter(description, defaults));
        }
    }
    let defaults = NetworkParameterDefaults::from_settings(network);
    let mut modes = vec![
        CfExpression::from("create-new"),
        CfExpression::from("use-existing"),
    ];
    // A sandbox's egress connector must name subnets, and CloudFormation cannot resolve the
    // account default VPC's. Withholding the value is what makes the answer unpickable: the
    // parameter is checked before the transform runs, where a template Rule is not yet reached.
    let restricted = restricts_network_mode(stack, target);
    let description = if restricted {
        "Choose create-new for a managed VPC, or use-existing for your VPC. This application's \
         private resources require explicit subnet IDs, which setup cannot discover from the \
         account default VPC."
    } else {
        modes.push(CfExpression::from("use-default"));
        "Choose create-new for a managed VPC, use-existing for your VPC, or use-default for the account default VPC."
    };
    // The declared network and the sandbox's connector are read from different places, so a stack
    // can ask for the account default while its sandbox forbids it. A default outside the allowed
    // values is rejected by CreateStack as a malformed template, which reads as a broken vendor
    // artifact rather than as the answer being unavailable.
    let default_mode = match network_mode_default(network) {
        "use-default" if restricted => "create-new",
        mode => mode,
    };
    template.parameters.insert(
        PARAM_NETWORK_MODE.to_string(),
        string_parameter(
            description,
            Some(default_mode.to_string()),
            Some(modes),
            false,
        ),
    );
    match network {
        Some(
            NetworkSettings::Create { .. }
            | NetworkSettings::UseDefault
            | NetworkSettings::ByoVpcAws { .. },
        ) => {
            template.parameters.insert(
                PARAM_VPC_CIDR.to_string(),
                text_parameter(
                    "Only used with create-new. CIDR for the new VPC; leave unset for the generated default.",
                    Some(defaults.cidr.unwrap_or_default()),
                ),
            );
            template.parameters.insert(
                PARAM_AVAILABILITY_ZONES.to_string(),
                number_parameter(
                    "Only used with create-new. Number of availability zones for the new VPC.",
                    u32::from(defaults.availability_zones),
                    Some(
                        if target.is_kubernetes()
                            || alien_core::sandbox_egress::has_sandbox_gateway(stack)
                        {
                            vec![CfExpression::from(2u8), CfExpression::from(3u8)]
                        } else {
                            vec![
                                CfExpression::from(1u8),
                                CfExpression::from(2u8),
                                CfExpression::from(3u8),
                            ]
                        },
                    ),
                ),
            );
            template.parameters.insert(
                PARAM_VPC_ID.to_string(),
                text_parameter(
                    "Only used with use-existing. Existing VPC ID.",
                    Some(defaults.vpc_id.unwrap_or_default()),
                ),
            );
            template.parameters.insert(
                PARAM_PUBLIC_SUBNET_IDS.to_string(),
                comma_list_parameter(
                    "Only used with use-existing. Existing public subnet IDs.",
                    defaults.public_subnet_ids,
                ),
            );
            template.parameters.insert(
                PARAM_PRIVATE_SUBNET_IDS.to_string(),
                comma_list_parameter(
                    "Only used with use-existing. Existing private subnet IDs.",
                    defaults.private_subnet_ids,
                ),
            );
            template.parameters.insert(
                PARAM_SECURITY_GROUP_IDS.to_string(),
                comma_list_parameter(
                    "Only used with use-existing. Existing security group IDs.",
                    defaults.security_group_ids,
                ),
            );
        }
        None | Some(NetworkSettings::ByoVpcGcp { .. } | NetworkSettings::ByoVnetAzure { .. }) => {}
    }
}

/// The machine counts the runtime accepts for each pool: the source's declared range, or the
/// planner's range for a pool the source does not declare.
fn runtime_compute_scale(
    source_stack: &Stack,
    compute: Option<&alien_core::ComputeSettings>,
) -> Result<HashMap<String, CapacityGroupScalePolicy>> {
    Ok(
        alien_core::compute_planner::plan_compute(source_stack, Platform::Aws, compute)?
            .pools
            .into_iter()
            .map(|pool| (pool.pool_id, pool.scale))
            .collect(),
    )
}

fn add_compute_parameters(
    template: &mut CfTemplate,
    stack: &Stack,
    runtime_scale: &HashMap<String, CapacityGroupScalePolicy>,
    compute: Option<&alien_core::ComputeSettings>,
) -> Result<()> {
    // An install may run a machine without room for its daemons, and CloudFormation refuses a
    // stack update whose parameter value is no longer allowed. Registration refuses such a
    // machine for a new install.
    let plan = alien_core::compute_planner::plan_compute_with_gates(
        stack,
        Platform::Aws,
        compute,
        None,
        None,
        None,
    )?;
    for group in compute_capacity_groups(stack) {
        let Some(selection) = compute.and_then(|settings| settings.pools.get(&group.group_id))
        else {
            continue;
        };
        let machine_parameter = compute_machine_parameter_name(&group.group_id);
        // Resource parameters can lower the release defaults, so a machine list
        // filtered against those defaults would reject valid smaller machines.
        // Preflight validates the selected machine against the selected resources.
        let has_resource_choices = stack.resources.values().any(|entry| {
            entry
                .config
                .downcast_ref::<alien_core::Container>()
                .is_some_and(|container| {
                    container
                        .resource_choices
                        .as_ref()
                        .is_some_and(|choices| choices.cpu.is_some() || choices.memory.is_some())
                })
        });
        let allowed_values = (!has_resource_choices)
            .then(|| &plan)
            .into_iter()
            .flat_map(|plan| &plan.pools)
            .find(|pool| pool.pool_id == group.group_id)
            .map(|pool| {
                pool.machines
                    .iter()
                    .filter(|machine| machine.available)
                    .map(|machine| CfExpression::from(machine.machine.as_str()))
                    .chain(std::iter::once(CfExpression::from("")))
                    .collect()
            });
        let description = format!(
            "Optional machine override for runtime compute pool '{}'. Leave empty for automatic sizing.",
            group.group_id
        );
        let default = Some(selection.machine().unwrap_or_default().to_string());
        // The value is inserted into the registration's JSON text, so without a list of
        // machines it still needs the pattern that keeps quotes and control characters out.
        let parameter = match allowed_values {
            Some(values) => string_parameter(&description, default, Some(values), false),
            None => text_parameter(&description, default),
        };
        template.parameters.insert(machine_parameter, parameter);

        if let Some(range) = offered_data_disk_sizes(group) {
            let without_disk = if range.min == 0 {
                " 0 runs the pool without a data disk."
            } else {
                ""
            };
            let mut parameter = number_parameter(
                &format!(
                    "Data disk size in GiB for each machine of runtime compute pool '{}' ({} to {}).{} Changing it replaces each machine; data on the old disks is not kept.",
                    group.group_id, range.min, range.max, without_disk
                ),
                selection.data_disk_gib().unwrap_or(range.default),
                None,
            );
            parameter.min_value = Some(CfExpression::from(range.min));
            parameter.max_value = Some(CfExpression::from(range.max));
            template
                .parameters
                .insert(compute_data_disk_parameter_name(&group.group_id), parameter);
        }

        // Setup preflights add workloads the source does not have (an internet sandbox's
        // egress gateway), so their pool can be missing from the source plan. No source declares
        // such a pool, so it gets a generated pool's range, as preflight gives it.
        let scale = runtime_scale
            .get(&group.group_id)
            .cloned()
            .unwrap_or_else(|| {
                alien_core::compute_planner::generated_pool_scale_policy(
                    selection.min_size().min(1),
                    selection.max_size(),
                    Some(selection.max_size()),
                )
            });
        let scale = &scale;
        match selection {
            ComputePoolSelection::Fixed { machines, .. } => {
                let (min, max) = fixed_machine_bounds(scale);
                let mut parameter = number_parameter(
                    &format!(
                        "Fixed machine count for runtime compute pool '{}'.",
                        group.group_id
                    ),
                    *machines,
                    None,
                );
                parameter.min_value = Some(CfExpression::from(min));
                parameter.max_value = Some(CfExpression::from(max));
                template.parameters.insert(
                    compute_fixed_machines_parameter_name(&group.group_id),
                    parameter,
                );
            }
            ComputePoolSelection::Autoscale { min, max, .. } => {
                let (min_range, max_range) = autoscale_machine_bounds(scale);
                if matches!(scale, CapacityGroupScalePolicy::Fixed { .. }) {
                    // A fixed policy takes an autoscaling selection only as N..N. CloudFormation
                    // cannot compare numbers, but the two counts must be the same value.
                    template.rules.insert(
                        format!("Compute{}FixedSize", pascal_identifier(&group.group_id)),
                        CfRule {
                            assertions: vec![CfRuleAssertion {
                                assertion: CfExpression::equals(
                                    CfExpression::ref_(compute_autoscale_min_parameter_name(
                                        &group.group_id,
                                    )),
                                    CfExpression::ref_(compute_autoscale_max_parameter_name(
                                        &group.group_id,
                                    )),
                                ),
                                assert_description: format!(
                                    "Runtime compute pool '{}' has a fixed size: its minimum and maximum machine counts must be equal.",
                                    group.group_id
                                ),
                            }],
                        },
                    );
                }
                let mut min_parameter = number_parameter(
                    &format!(
                        "Minimum machine count for runtime compute pool '{}'.",
                        group.group_id
                    ),
                    *min,
                    None,
                );
                min_parameter.min_value = Some(CfExpression::from(min_range.0));
                min_parameter.max_value = Some(CfExpression::from(min_range.1));
                template.parameters.insert(
                    compute_autoscale_min_parameter_name(&group.group_id),
                    min_parameter,
                );

                let mut max_parameter = number_parameter(
                    &format!(
                        "Maximum machine count for runtime compute pool '{}'.",
                        group.group_id
                    ),
                    *max,
                    None,
                );
                max_parameter.min_value = Some(CfExpression::from(max_range.0));
                max_parameter.max_value = Some(CfExpression::from(max_range.1));
                template.parameters.insert(
                    compute_autoscale_max_parameter_name(&group.group_id),
                    max_parameter,
                );
            }
        }
    }
    Ok(())
}

/// A fixed count must satisfy both ranges of an autoscaling policy, which accepts fixed N as N..N.
/// Registration refuses a fixed count of zero, also for a pool that may run none while idle.
fn fixed_machine_bounds(scale: &CapacityGroupScalePolicy) -> (u32, u32) {
    let (min, max) = match scale {
        CapacityGroupScalePolicy::Fixed { machines } => (machines.min, machines.max),
        CapacityGroupScalePolicy::Autoscale { min, max } => {
            (min.min.max(max.min), min.max.min(max.max))
        }
    };
    (min.max(1), max)
}

/// A fixed policy accepts an autoscaling selection only as N..N, with N inside its range.
fn autoscale_machine_bounds(scale: &CapacityGroupScalePolicy) -> ((u32, u32), (u32, u32)) {
    match scale {
        CapacityGroupScalePolicy::Fixed { machines } => {
            ((machines.min, machines.max), (machines.min, machines.max))
        }
        CapacityGroupScalePolicy::Autoscale { min, max } => {
            ((min.min, min.max), (max.min, max.max))
        }
    }
}

fn add_container_resource_parameters(
    template: &mut CfTemplate,
    stack: &Stack,
    compute: Option<&alien_core::ComputeSettings>,
) -> Result<()> {
    let mut resolved = stack.clone();
    alien_core::container_resources::resolve_container_resources(&mut resolved, compute)?;
    let mut containers: Vec<_> = resolved
        .resources
        .values()
        .filter_map(|entry| entry.config.downcast_ref::<Container>())
        .filter(|container| {
            container.resource_choices.is_some() || container.persistent_storage.is_some()
        })
        .collect();
    containers.sort_by(|a, b| a.id.cmp(&b.id));
    for container in containers {
        let choices = container.resource_choices.clone().unwrap_or_default();
        let prefix = format!("Container{}", pascal_identifier(&container.id));
        for suffix in ["Cpu", "Memory", "VolumeSizeGib"] {
            if template
                .parameters
                .contains_key(&format!("{prefix}{suffix}"))
            {
                return Err(AlienError::new(ErrorData::OperationNotSupported {
                    operation: "generate container resource parameters".to_string(),
                    reason: format!("Container '{}' produces a duplicate CloudFormation parameter name; use distinct alphanumeric container names", container.id),
                }));
            }
        }
        if let Some(storage) = &container.persistent_storage {
            let size = alien_core::container_resources::parse_volume_size_gib(&storage.size)
                .map_err(|message| {
                    AlienError::new(ErrorData::ContainerResourceSelectionInvalid {
                        reason: message,
                        dimension: "volumeSizeGib".into(),
                        resource_id: container.id.clone(),
                    })
                })?;
            let mut parameter = number_parameter(
                "Persistent volume capacity per replica, in GiB. Existing volumes can only grow.",
                size,
                None,
            );
            parameter.min_value = Some(CfExpression::from(1u32));
            parameter.max_value = Some(CfExpression::from(65536u32));
            template
                .parameters
                .insert(format!("{prefix}VolumeSizeGib"), parameter);
        }
        if let Some(range) = choices.cpu.as_ref() {
            let mut parameter =
                number_parameter("CPU allocation per container replica, in vCPUs.", 1, None);
            parameter.default = Some(CfExpression::Number(
                alien_core::instance_catalog::parse_cpu(&container.cpu.desired)
                    .expect("resolver validated CPU"),
            ));
            parameter.min_value = Some(CfExpression::Number(
                alien_core::instance_catalog::parse_cpu(&range.min)
                    .expect("resolver validated CPU"),
            ));
            parameter.max_value = Some(CfExpression::Number(
                alien_core::instance_catalog::parse_cpu(&range.max)
                    .expect("resolver validated CPU"),
            ));
            template
                .parameters
                .insert(format!("{prefix}Cpu"), parameter);
        }
        if choices.memory.is_some() {
            template.parameters.insert(
                format!("{prefix}Memory"),
                text_parameter(
                    "Memory allocation per container replica, using Ki, Mi, Gi, or Ti.",
                    Some(container.memory.desired.clone()),
                ),
            );
        }
    }
    Ok(())
}

fn add_supported_region_rule(template: &mut CfTemplate, registration: &RegistrationMode) {
    let supported_regions = registration.supported_regions();
    if supported_regions.is_empty() {
        return;
    }

    let regions = supported_regions.join(", ");
    template.rules.insert(
        RULE_SUPPORTED_AWS_REGION.to_string(),
        CfRule {
            assertions: vec![CfRuleAssertion {
                assertion: CfExpression::contains(
                    CfExpression::list(supported_regions.into_iter().map(CfExpression::from)),
                    CfExpression::ref_("AWS::Region"),
                ),
                assert_description: format!(
                    "This template can only be launched in AWS regions supported by this environment: {regions}."
                ),
            }],
        },
    );
}

fn add_custom_domain_certificate_rule(template: &mut CfTemplate) {
    template.rules.insert(
        RULE_CUSTOM_DOMAIN_CERTIFICATE.to_string(),
        CfRule {
            assertions: vec![CfRuleAssertion {
                assertion: CfExpression::or([
                    equals_ref(PARAM_DOMAIN_NAME, ""),
                    CfExpression::not(equals_ref(PARAM_CERTIFICATE_ARN, "")),
                ]),
                assert_description: "CertificateArn must be set to an AWS ACM certificate ARN when DomainName is set.".to_string(),
            }],
        },
    );
}

/// One condition per region slot of a registry whose replication regions come
/// from a deployer input; the registry emitter references them by name.
fn add_replication_region_conditions(
    template: &mut CfTemplate,
    stack: &Stack,
    platform: alien_core::Platform,
) {
    use crate::emitters::aws::artifact_registry::{
        replication_input_is_conditional, replication_slot_condition,
        replication_slot_condition_expression, MAX_REPLICATION_REGION_SLOTS,
    };
    for (_, entry) in stack.resources() {
        let Some(registry) = entry.config.downcast_ref::<alien_core::ArtifactRegistry>() else {
            continue;
        };
        let Some(input_id) = registry.replication_regions_input.as_deref() else {
            continue;
        };
        // An input that is not a parameter has no slots; the registry emitter reports it.
        let Some(conditional) = replication_input_is_conditional(stack, platform, input_id) else {
            continue;
        };
        for slot in 0..=MAX_REPLICATION_REGION_SLOTS {
            template.conditions.insert(
                replication_slot_condition(input_id, slot),
                replication_slot_condition_expression(input_id, conditional, slot),
            );
        }
    }
}

/// The slots read the parameter directly, so the generic "has a value"
/// condition for a replication input is defined and unused (W8001) unless
/// registration uses it. Runs once the whole template is built.
fn prune_unused_replication_input_conditions(template: &mut CfTemplate, stack: &Stack) {
    for (_, entry) in stack.resources() {
        let Some(registry) = entry.config.downcast_ref::<alien_core::ArtifactRegistry>() else {
            continue;
        };
        let Some(input_id) = registry.replication_regions_input.as_deref() else {
            continue;
        };
        let generic = format!(
            "Has{}",
            crate::generator::stack_input_parameter_name_for_id(input_id)
        );
        if !condition_is_referenced(template, &generic) {
            template.conditions.shift_remove(&generic);
        }
    }
}

/// True when a resource, output or other section (not Conditions) names the
/// condition, e.g. in `Condition` or `Fn::If`.
fn condition_is_referenced(template: &CfTemplate, name: &str) -> bool {
    let needle = format!("\"{name}\"");
    let mut without_conditions = template.clone();
    without_conditions.conditions.clear();
    serde_json::to_string(&without_conditions)
        .map(|text| text.contains(&needle))
        .unwrap_or(true)
}

fn add_list_parameter_condition(template: &mut CfTemplate, parameter: &str) {
    template.conditions.insert(
        format!("Has{parameter}"),
        CfExpression::not(CfExpression::equals(
            CfExpression::join("", CfExpression::ref_(parameter)),
            CfExpression::from(""),
        )),
    );
}

fn add_standard_conditions(
    template: &mut CfTemplate,
    stack: &Stack,
    settings: &StackSettings,
    supports_custom_domain: bool,
    target: CloudFormationTarget,
) {
    for parameter in [
        PARAM_PUBLIC_SUBNET_IDS,
        PARAM_PRIVATE_SUBNET_IDS,
        PARAM_SECURITY_GROUP_IDS,
    ] {
        if template.parameters.contains_key(parameter) {
            add_list_parameter_condition(template, parameter);
        }
    }
    let has_created_network = stack_has_created_network(stack, settings.setup_management, target);
    if !target.is_kubernetes() && alien_core::sandbox_egress::has_sandbox_gateway(stack) {
        // True when the list has exactly three entries. Conditions are evaluated on
        // every create and update, including create-new installs that leave the list
        // empty, and `Fn::Select` past the end fails the operation. Padding the list
        // with three empty entries first makes indexes 2 and 3 always selectable: the
        // third entry is set and the fourth is the first pad.
        let padded = CfExpression::object([(
            "Fn::Split",
            CfExpression::list([
                CfExpression::from(","),
                CfExpression::join(
                    ",",
                    CfExpression::list([
                        CfExpression::join(",", CfExpression::ref_("SandboxGatewaySubnetCidrs")),
                        CfExpression::from(""),
                        CfExpression::from(""),
                        CfExpression::from(""),
                    ]),
                ),
            ]),
        )]);
        let entry = |index: i64| {
            CfExpression::object([(
                "Fn::Select",
                CfExpression::list([CfExpression::Integer(index), padded.clone()]),
            )])
        };
        template.conditions.insert(
            "SandboxGatewayHasThirdSubnet".into(),
            CfExpression::and([
                CfExpression::not(CfExpression::equals(entry(2), CfExpression::from(""))),
                CfExpression::equals(entry(3), CfExpression::from("")),
            ]),
        );
    }
    if has_dynamic_aws_network_settings(settings.network.as_ref()) || has_created_network {
        template.conditions.insert(
            CONDITION_NETWORK_MODE_CREATE.to_string(),
            equals_ref(PARAM_NETWORK_MODE, "create-new"),
        );
        // Without use-default there is nothing left for this to distinguish, and every branch it
        // guarded has collapsed, so defining it would leave an unused condition behind.
        //
        // That this stays in step with whoever still references the condition is not left to
        // reading: cfn-lint runs on every rendered template in these tests and fails both ways —
        // W8001 for a condition defined and unused, an error for one referenced and undefined.
        if !restricts_network_mode(stack, target) {
            template.conditions.insert(
                CONDITION_NETWORK_MODE_USE_EXISTING.to_string(),
                equals_ref(PARAM_NETWORK_MODE, "use-existing"),
            );
        }
        if !restricts_network_mode(stack, target)
            && has_created_network
            && stack.resources().any(|(_id, entry)| {
                entry.lifecycle == alien_core::ResourceLifecycle::Frozen
                    && (entry
                        .config
                        .downcast_ref::<alien_core::Postgres>()
                        .is_some()
                        || entry.config.downcast_ref::<alien_core::Redis>().is_some()
                        // The verifier names the subnets functions and machines join.
                        || entry
                            .config
                            .downcast_ref::<alien_core::SigningVerifier>()
                            .is_some())
            })
        {
            template.conditions.insert(
                crate::emitters::aws::helpers::CONDITION_NETWORK_MODE_HAS_NAMED_SUBNETS.to_string(),
                CfExpression::or([
                    equals_ref(PARAM_NETWORK_MODE, "create-new"),
                    equals_ref(PARAM_NETWORK_MODE, "use-existing"),
                ]),
            );
        }
    }
    if has_created_network {
        template.conditions.insert(
            CONDITION_NETWORK_AZ2.to_string(),
            CfExpression::not(CfExpression::equals(
                CfExpression::ref_(PARAM_AVAILABILITY_ZONES),
                CfExpression::from(1u8),
            )),
        );
        template.conditions.insert(
            CONDITION_NETWORK_AZ3.to_string(),
            CfExpression::equals(
                CfExpression::ref_(PARAM_AVAILABILITY_ZONES),
                CfExpression::from(3u8),
            ),
        );
        template.conditions.insert(
            CONDITION_NETWORK_CREATE_AZ2.to_string(),
            CfExpression::and([
                equals_ref(PARAM_NETWORK_MODE, "create-new"),
                condition_ref(CONDITION_NETWORK_AZ2),
            ]),
        );
        template.conditions.insert(
            CONDITION_NETWORK_CREATE_AZ3.to_string(),
            CfExpression::and([
                equals_ref(PARAM_NETWORK_MODE, "create-new"),
                condition_ref(CONDITION_NETWORK_AZ3),
            ]),
        );
        if selects_zones_for_machines(stack, settings, target) {
            template.conditions.insert(
                machine_availability_zones::CONDITION.to_string(),
                CfExpression::and([
                    equals_ref(PARAM_NETWORK_MODE, "create-new"),
                    equals_ref(machine_availability_zones::PARAMETER, "true"),
                ]),
            );
        }
    }
    if has_dynamic_aws_network_settings(settings.network.as_ref()) || has_created_network {
        template.conditions.insert(
            CONDITION_HAS_VPC_CIDR.to_string(),
            CfExpression::not(equals_ref(PARAM_VPC_CIDR, "")),
        );
    }
    if supports_custom_domain {
        template.conditions.insert(
            CONDITION_HAS_DOMAIN_NAME.to_string(),
            CfExpression::not(equals_ref(PARAM_DOMAIN_NAME, "")),
        );
        if !target.is_kubernetes() && public_http_resource_ids(stack).len() > 1 {
            let ids = public_http_resource_ids(stack);
            for (index, id) in ids.iter().enumerate().take(ids.len() - 1) {
                template.conditions.insert(
                    format!("CustomDomainResource{index}"),
                    equals_ref(PARAM_DOMAIN_RESOURCE, id),
                );
            }
        }
    }
}

/// Whether setup creates the network and the template offers `SelectZonesForMachines`.
fn selects_zones_for_machines(
    stack: &Stack,
    settings: &StackSettings,
    target: CloudFormationTarget,
) -> bool {
    machine_availability_zones::required(stack, target.is_kubernetes())
        && stack_has_created_network(stack, settings.setup_management, target)
}

fn stack_has_created_network(
    stack: &Stack,
    management: alien_core::SetupManagement,
    target: CloudFormationTarget,
) -> bool {
    let setup_target = alien_core::SetupTarget::from_cloud(Platform::Aws, target.is_kubernetes());
    stack.resources().any(|(_resource_id, resource)| {
        alien_core::emits_package_scaffolding(resource, management, setup_target)
            && resource
                .config
                .downcast_ref::<Network>()
                .is_some_and(|network| matches!(network.settings, NetworkSettings::Create { .. }))
    })
}

fn has_dynamic_aws_network_settings(network: Option<&NetworkSettings>) -> bool {
    matches!(
        network,
        Some(
            NetworkSettings::Create { .. }
                | NetworkSettings::UseDefault
                | NetworkSettings::ByoVpcAws { .. }
        )
    )
}

fn add_console_interface_metadata(
    template: &mut CfTemplate,
    stack: &Stack,
    settings: &StackSettings,
    supports_custom_domain: bool,
    stack_inputs: &[StackInputDefinition],
    bindings_only: bool,
    uses_custom_registration: bool,
    profile: alien_core::SetupConfigurationProfile,
) {
    let mut network_parameters = network_parameter_names(settings.network.as_ref());
    if template
        .parameters
        .contains_key(machine_availability_zones::PARAMETER)
    {
        network_parameters.push(machine_availability_zones::PARAMETER);
    }
    let compute_parameters = compute_parameter_names(stack, settings.compute.as_ref());
    let registration_parameters = if uses_custom_registration {
        vec![PARAM_TOKEN, PARAM_MANAGING_ROLE_ARN]
    } else {
        vec![PARAM_MANAGING_ROLE_ARN]
    };
    let mut parameter_groups = vec![json!({
        "Label": { "default": "Registration" },
        "Parameters": registration_parameters
    })];
    if !bindings_only {
        parameter_groups[0]["Parameters"]
            .as_array_mut()
            .expect("registration parameter group is an array")
            .push(json!(PARAM_MANAGING_ACCOUNT_ID));
    }
    if !network_parameters.is_empty() {
        parameter_groups.push(json!({
            "Label": { "default": "Network" },
            "Parameters": network_parameters
        }));
    }
    if supports_custom_domain {
        let mut parameters = vec![
            PARAM_DOMAIN_NAME,
            PARAM_HOSTED_ZONE_ID,
            PARAM_CERTIFICATE_ARN,
        ];
        if template.parameters.contains_key(PARAM_DOMAIN_RESOURCE) {
            parameters.insert(0, PARAM_DOMAIN_RESOURCE);
        }
        parameter_groups.push(json!({
            "Label": { "default": "Custom domain" },
            "Parameters": parameters
        }));
    }
    if !stack_inputs.is_empty() {
        parameter_groups.push(json!({
            "Label": { "default": "Application inputs" },
            "Parameters": stack_inputs
                .iter()
                .map(stack_input_parameter_name)
                .collect::<Vec<_>>()
        }));
    }
    if !compute_parameters.is_empty() {
        parameter_groups.push(json!({
            "Label": { "default": "Runtime compute" },
            "Parameters": compute_parameters
        }));
    }
    if !bindings_only && profile == alien_core::SetupConfigurationProfile::Advanced {
        parameter_groups.push(json!({
            "Label": { "default": "Operations" },
            "Parameters": [
                PARAM_UPDATES_MODE,
                PARAM_TELEMETRY_MODE,
                PARAM_HEARTBEATS_MODE
            ]
        }));
    }

    let mut parameter_labels = serde_json::Map::new();
    if uses_custom_registration {
        insert_parameter_label(&mut parameter_labels, PARAM_TOKEN, "Install token");
    }
    insert_parameter_label(
        &mut parameter_labels,
        PARAM_MANAGING_ROLE_ARN,
        "Management role ARN",
    );
    if !bindings_only {
        insert_parameter_label(
            &mut parameter_labels,
            PARAM_MANAGING_ACCOUNT_ID,
            "Image account ID",
        );
    }
    for &parameter in &network_parameters {
        let label = match parameter {
            PARAM_VPC_CIDR => "VPC CIDR",
            PARAM_AVAILABILITY_ZONES => "Availability zones",
            PARAM_VPC_ID => "VPC ID",
            PARAM_PUBLIC_SUBNET_IDS => "Public subnet IDs",
            PARAM_PRIVATE_SUBNET_IDS => "Private subnet IDs",
            PARAM_SECURITY_GROUP_IDS => "Security group IDs",
            PARAM_NETWORK_MODE => "Network",
            machine_availability_zones::PARAMETER => "Zones that offer the machines",
            _ => continue,
        };
        insert_parameter_label(&mut parameter_labels, parameter, label);
    }
    if supports_custom_domain {
        insert_parameter_label(&mut parameter_labels, PARAM_DOMAIN_NAME, "Domain name");
        insert_parameter_label(
            &mut parameter_labels,
            PARAM_HOSTED_ZONE_ID,
            "Hosted zone ID",
        );
        insert_parameter_label(
            &mut parameter_labels,
            PARAM_CERTIFICATE_ARN,
            "Certificate ARN",
        );
    }
    for input in stack_inputs {
        insert_parameter_label(
            &mut parameter_labels,
            &stack_input_parameter_name(input),
            &input.label,
        );
    }
    for (parameter, label) in compute_parameter_labels(stack, settings.compute.as_ref()) {
        // Setup-update instructions name these by key; the label shows it too.
        insert_parameter_label(
            &mut parameter_labels,
            &parameter,
            &format!("{label} ({parameter})"),
        );
    }
    if !bindings_only && profile == alien_core::SetupConfigurationProfile::Advanced {
        insert_parameter_label(&mut parameter_labels, PARAM_UPDATES_MODE, "Updates");
        insert_parameter_label(&mut parameter_labels, PARAM_TELEMETRY_MODE, "Telemetry");
        insert_parameter_label(&mut parameter_labels, PARAM_HEARTBEATS_MODE, "Heartbeats");
    }

    template.metadata.insert(
        "AWS::CloudFormation::Interface".to_string(),
        json!({
            "ParameterGroups": parameter_groups,
            "ParameterLabels": parameter_labels
        }),
    );
}

fn network_parameter_names(network: Option<&NetworkSettings>) -> Vec<&'static str> {
    match network {
        Some(
            NetworkSettings::UseDefault
            | NetworkSettings::Create { .. }
            | NetworkSettings::ByoVpcAws { .. },
        ) => vec![
            PARAM_NETWORK_MODE,
            PARAM_VPC_CIDR,
            PARAM_AVAILABILITY_ZONES,
            PARAM_VPC_ID,
            PARAM_PUBLIC_SUBNET_IDS,
            PARAM_PRIVATE_SUBNET_IDS,
            PARAM_SECURITY_GROUP_IDS,
        ],
        None | Some(NetworkSettings::ByoVpcGcp { .. } | NetworkSettings::ByoVnetAzure { .. }) => {
            Vec::new()
        }
    }
}

fn compute_capacity_groups(stack: &Stack) -> Vec<&CapacityGroup> {
    let mut groups: Vec<&CapacityGroup> = stack
        .resources()
        .filter_map(|(_resource_id, resource)| resource.config.downcast_ref::<ComputeCluster>())
        .flat_map(|cluster| cluster.capacity_groups.iter())
        .collect();
    groups.sort_by(|left, right| left.group_id.cmp(&right.group_id));
    groups
}

fn compute_parameter_names(
    stack: &Stack,
    compute: Option<&alien_core::ComputeSettings>,
) -> Vec<String> {
    let mut parameters = Vec::new();
    for group in compute_capacity_groups(stack) {
        let Some(selection) = compute.and_then(|settings| settings.pools.get(&group.group_id))
        else {
            continue;
        };
        parameters.push(compute_machine_parameter_name(&group.group_id));
        match selection {
            ComputePoolSelection::Fixed { .. } => {
                parameters.push(compute_fixed_machines_parameter_name(&group.group_id));
            }
            ComputePoolSelection::Autoscale { .. } => {
                parameters.push(compute_autoscale_min_parameter_name(&group.group_id));
                parameters.push(compute_autoscale_max_parameter_name(&group.group_id));
            }
        }
    }
    parameters
}

fn compute_parameter_labels(
    stack: &Stack,
    compute: Option<&alien_core::ComputeSettings>,
) -> Vec<(String, String)> {
    let mut labels = Vec::new();
    for group in compute_capacity_groups(stack) {
        let Some(selection) = compute.and_then(|settings| settings.pools.get(&group.group_id))
        else {
            continue;
        };
        let label_prefix = compute_pool_label(&group.group_id);
        labels.push((
            compute_machine_parameter_name(&group.group_id),
            format!("{label_prefix} machine"),
        ));
        match selection {
            ComputePoolSelection::Fixed { .. } => labels.push((
                compute_fixed_machines_parameter_name(&group.group_id),
                format!("{label_prefix} machines"),
            )),
            ComputePoolSelection::Autoscale { .. } => {
                labels.push((
                    compute_autoscale_min_parameter_name(&group.group_id),
                    format!("{label_prefix} minimum machines"),
                ));
                labels.push((
                    compute_autoscale_max_parameter_name(&group.group_id),
                    format!("{label_prefix} maximum machines"),
                ));
            }
        }
    }
    labels
}

fn compute_settings_expression(
    stack: &Stack,
    compute: Option<&alien_core::ComputeSettings>,
) -> Option<CfExpression> {
    let mut pools = Vec::new();
    for group in compute_capacity_groups(stack) {
        let Some(selection) = compute.and_then(|settings| settings.pools.get(&group.group_id))
        else {
            continue;
        };
        let machine = (
            "machine",
            CfExpression::ref_(compute_machine_parameter_name(&group.group_id)),
        );
        let mut fields = match selection {
            ComputePoolSelection::Fixed { .. } => vec![
                ("mode", CfExpression::from("fixed")),
                (
                    "machines",
                    CfExpression::ref_(compute_fixed_machines_parameter_name(&group.group_id)),
                ),
                machine,
            ],
            ComputePoolSelection::Autoscale { .. } => vec![
                ("mode", CfExpression::from("autoscale")),
                (
                    "min",
                    CfExpression::ref_(compute_autoscale_min_parameter_name(&group.group_id)),
                ),
                (
                    "max",
                    CfExpression::ref_(compute_autoscale_max_parameter_name(&group.group_id)),
                ),
                machine,
            ],
        };
        if offered_data_disk_sizes(group).is_some() {
            fields.push((
                "dataDiskGib",
                CfExpression::ref_(compute_data_disk_parameter_name(&group.group_id)),
            ));
        }
        if let Some(failure_domains) = selection.failure_domains() {
            fields.push((
                "failure_domains",
                CfExpression::object([
                    (
                        "spread",
                        CfExpression::from(u32::from(failure_domains.spread)),
                    ),
                    (
                        "selectedFailureDomains",
                        CfExpression::list(
                            failure_domains
                                .selected_failure_domains
                                .iter()
                                .cloned()
                                .map(CfExpression::from),
                        ),
                    ),
                ]),
            ));
        }
        let expression = CfExpression::object(fields);
        pools.push((group.group_id.as_str(), expression));
    }
    let mut fields = Vec::new();
    if !pools.is_empty() {
        fields.push(("pools", CfExpression::object(pools)));
    }
    let mut containers = Vec::new();
    let mut ids: Vec<_> = stack.resources.keys().collect();
    ids.sort();
    for id in ids {
        let Some(container) = stack.resources[id]
            .config
            .downcast_ref::<alien_core::Container>()
        else {
            continue;
        };
        let choices = container.resource_choices.clone().unwrap_or_default();
        let prefix = format!("Container{}", pascal_identifier(id));
        let mut allocation = Vec::new();
        if container.persistent_storage.is_some() {
            allocation.push((
                "volumeSizeGib",
                CfExpression::ref_(format!("{prefix}VolumeSizeGib")),
            ));
        }
        if choices.cpu.is_some() {
            allocation.push(("cpu", CfExpression::ref_(format!("{prefix}Cpu"))));
        }
        if choices.memory.is_some() {
            allocation.push(("memory", CfExpression::ref_(format!("{prefix}Memory"))));
        }
        if !allocation.is_empty() {
            containers.push((id.as_str(), CfExpression::object(allocation)));
        }
    }
    if !containers.is_empty() {
        fields.push(("containers", CfExpression::object(containers)));
    }
    (!fields.is_empty()).then(|| CfExpression::object(fields))
}

/// The data disk sizes a pool lets the installer choose from, when it offers
/// more than one. A fixed size needs no parameter.
fn offered_data_disk_sizes(group: &CapacityGroup) -> Option<alien_core::ComputeChoiceRange> {
    group
        .data_disk_choices()
        .filter(|range| range.min < range.max)
}

fn compute_data_disk_parameter_name(pool_id: &str) -> String {
    format!("Compute{}DataDiskGib", pascal_identifier(pool_id))
}

pub(crate) fn compute_machine_parameter_name(pool_id: &str) -> String {
    format!("Compute{}Machine", pascal_identifier(pool_id))
}

fn compute_fixed_machines_parameter_name(pool_id: &str) -> String {
    format!("Compute{}Machines", pascal_identifier(pool_id))
}

fn compute_autoscale_min_parameter_name(pool_id: &str) -> String {
    format!("Compute{}Min", pascal_identifier(pool_id))
}

fn compute_autoscale_max_parameter_name(pool_id: &str) -> String {
    format!("Compute{}Max", pascal_identifier(pool_id))
}

fn compute_pool_label(pool_id: &str) -> String {
    pool_id
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn pascal_identifier(value: &str) -> String {
    let mut output = String::new();
    let mut uppercase_next = true;
    for character in value.chars() {
        if character.is_ascii_alphanumeric() {
            if uppercase_next {
                output.push(character.to_ascii_uppercase());
                uppercase_next = false;
            } else {
                output.push(character);
            }
        } else {
            uppercase_next = true;
        }
    }
    if output.is_empty() {
        "Pool".to_string()
    } else if matches!(output.chars().next(), Some(character) if character.is_ascii_digit()) {
        format!("Pool{output}")
    } else {
        output
    }
}

fn insert_parameter_label(
    labels: &mut serde_json::Map<String, serde_json::Value>,
    parameter: &str,
    label: &str,
) {
    labels.insert(parameter.to_string(), json!({ "default": label }));
}

/// Declare `ManagementExternalId` when an emitted role trusts the managing
/// role through [`managing_role_trust_condition`].
///
/// The parameter defaults to empty so a stack created before it existed can
/// be updated to this template with no new input and keep its old trust. New
/// installations get the value from the setup page, and registration refuses
/// a new installation that leaves it empty.
///
/// [`managing_role_trust_condition`]: crate::emitters::aws::helpers::managing_role_trust_condition
fn add_management_external_id_parameter(template: &mut CfTemplate) {
    let trusts_managing_role = template.resources.values().any(|resource| {
        resource
            .properties
            .values()
            .any(|value| expression_references(value, CONDITION_HAS_MANAGEMENT_EXTERNAL_ID))
    });
    if !trusts_managing_role {
        return;
    }
    template.parameters.insert(
        PARAM_MANAGEMENT_EXTERNAL_ID.to_string(),
        CfParameter {
            allowed_pattern: Some(MANAGEMENT_EXTERNAL_ID_PARAMETER_PATTERN.to_string()),
            constraint_description: Some(
                "Paste the ExternalId shown on the setup page: 32 to 128 letters and digits."
                    .to_string(),
            ),
            max_length: Some(MANAGEMENT_EXTERNAL_ID_MAX_LENGTH as u32),
            ..string_parameter(
                "ExternalId from the setup page. The management roles require it on every \
                 AssumeRole, so only this installation's control plane can use them. Leave it \
                 empty only to update a stack created before this parameter existed.",
                Some(String::new()),
                None,
                true,
            )
        },
    );
    template.conditions.insert(
        CONDITION_HAS_MANAGEMENT_EXTERNAL_ID.to_string(),
        CfExpression::not(CfExpression::equals(
            CfExpression::ref_(PARAM_MANAGEMENT_EXTERNAL_ID),
            CfExpression::from(""),
        )),
    );
    if let Some(interface) = template.metadata.get_mut("AWS::CloudFormation::Interface") {
        if let Some(Value::Array(registration)) =
            interface.pointer_mut("/ParameterGroups/0/Parameters")
        {
            registration.push(json!(PARAM_MANAGEMENT_EXTERNAL_ID));
        }
        if let Some(Value::Object(labels)) = interface.get_mut("ParameterLabels") {
            labels.insert(
                PARAM_MANAGEMENT_EXTERNAL_ID.to_string(),
                json!({ "default": format!("Management ExternalId ({PARAM_MANAGEMENT_EXTERNAL_ID})") }),
            );
        }
    }
}

/// Narrow `ManagementExternalId` and `ManagingRoleArn` as [`ManagementTrustOptions`] asks.
fn apply_management_trust(template: &mut CfTemplate, trust: &ManagementTrustOptions) -> Result<()> {
    if trust.require_external_id {
        if let Some(parameter) = template.parameters.get_mut(PARAM_MANAGEMENT_EXTERNAL_ID) {
            parameter.default = None;
            parameter.allowed_pattern =
                Some(MANAGEMENT_EXTERNAL_ID_REQUIRED_PARAMETER_PATTERN.to_string());
            parameter.min_length = Some(MANAGEMENT_EXTERNAL_ID_MIN_LENGTH as u32);
            parameter.description = Some(
                "ExternalId from the setup page. The management roles require it on every \
                 AssumeRole, so only this installation's control plane can use them."
                    .to_string(),
            );
        }
    }
    if !trust.allowed_managing_role_arns.is_empty() {
        for arn in &trust.allowed_managing_role_arns {
            if !is_iam_role_arn(arn) {
                return Err(AlienError::new(ErrorData::ManagingRoleArnInvalid {
                    arn: arn.clone(),
                }));
            }
        }
        let parameter = template
            .parameters
            .get_mut(PARAM_MANAGING_ROLE_ARN)
            .ok_or_else(|| {
                AlienError::new(ErrorData::OperationNotSupported {
                    operation: format!("restrict {PARAM_MANAGING_ROLE_ARN}"),
                    reason: "the template declares no such parameter".to_string(),
                })
            })?;
        // An empty default would not be one of the allowed values. Installed
        // stacks keep their value on update, and new installs pass it in the
        // launch link.
        parameter.default = None;
        parameter.allowed_values = Some(
            trust
                .allowed_managing_role_arns
                .iter()
                .map(|arn| CfExpression::from(arn.clone()))
                .collect(),
        );
        parameter.constraint_description = Some(format!(
            "Use the management role ARN from the setup page: {}.",
            trust.allowed_managing_role_arns.join(" or ")
        ));
    }
    Ok(())
}

/// `arn:<partition>:iam::<12-digit account>:role/<optional path/><name>`. IAM
/// allows any printable ASCII character in a role path and only letters,
/// digits and `+=,.@_-` in the name.
fn is_iam_role_arn(arn: &str) -> bool {
    let parts: Vec<&str> = arn.splitn(6, ':').collect();
    let [prefix, partition, service, region, account, resource] = parts[..] else {
        return false;
    };
    let Some(role) = resource.strip_prefix("role/") else {
        return false;
    };
    let (path, name) = role.rsplit_once('/').unwrap_or(("", role));
    prefix == "arn"
        && partition.starts_with("aws")
        && partition
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
        && service == "iam"
        && region.is_empty()
        && account.len() == 12
        && account.bytes().all(|byte| byte.is_ascii_digit())
        && path.bytes().all(|byte| byte.is_ascii_graphic())
        && !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+=,.@_-".contains(&byte))
}

fn add_custom_resource(
    template: &mut CfTemplate,
    setup_import_format_version: u32,
    service_token: CfExpression,
    management_config: Option<CfExpression>,
    stack_settings: CfExpression,
    options: &CloudFormationOptions<'_>,
    resources: CfExpression,
    input_values: CfExpression,
    callback_url: Option<&str>,
) -> Result<()> {
    // On stack delete the registration must go first: its delete callback
    // tears down the runtime resources, which still run on the setup's roles
    // and network. Every other resource is therefore a dependency.
    let depends_on = template
        .resources
        .iter()
        .filter_map(|(logical_id, resource)| {
            resource.condition.is_none().then_some(logical_id.clone())
        })
        .collect();
    // DependsOn cannot name a conditional resource: CloudFormation rejects the
    // template when that resource's condition is false. A `Ref` inside a
    // matching `Fn::If` is a dependency only when the resource exists.
    let mut conditional: Vec<(&String, &String)> = template
        .resources
        .iter()
        .filter_map(|(logical_id, resource)| {
            resource
                .condition
                .as_ref()
                .map(|condition| (logical_id, condition))
        })
        .collect();
    conditional.sort();
    let conditional_dependencies: Vec<CfExpression> = conditional
        .into_iter()
        .map(|(logical_id, condition)| {
            CfExpression::if_(
                condition.clone(),
                CfExpression::ref_(logical_id.clone()),
                CfExpression::no_value(),
            )
        })
        .collect();
    let mut resource = CfResource::new(
        REGISTRATION_RESOURCE.to_string(),
        "AWS::CloudFormation::CustomResource".to_string(),
    );
    resource.depends_on = depends_on;
    // Emit an explicit name so registered deployments mirror the CFN stack list
    // verbatim; callers who want a different identity can rewire the property
    // post-rendering.
    resource.properties = indexmap! {
        "ServiceToken".to_string() => service_token,
        "Token".to_string() => CfExpression::ref_(PARAM_TOKEN),
        "DeploymentName".to_string() => CfExpression::ref_("AWS::StackName"),
        "ResourcePrefix".to_string() => CfExpression::ref_("AWS::StackName"),
        "SourceKind".to_string() => CfExpression::from("cloudformation"),
        "Platform".to_string() => CfExpression::from(options.target.deployment_platform().as_str()),
        "Region".to_string() => CfExpression::ref_("AWS::Region"),
        "SetupTarget".to_string() => CfExpression::from(options.setup_target.clone()),
        "SetupImportFormatVersion".to_string() => CfExpression::from(setup_import_format_version),
        "SetupFingerprint".to_string() => CfExpression::from(options.setup_fingerprint.clone()),
        "SetupFingerprintVersion".to_string() => CfExpression::from(options.setup_fingerprint_version),
        "StackSettings".to_string() => stack_settings,
        "Resources".to_string() => resources,
    };
    if let Some(management_config) = management_config {
        // Keep the property where it always was, between the setup fields and
        // `StackSettings`, so AWS templates render byte-identically.
        let position = resource
            .properties
            .get_index_of("StackSettings")
            .unwrap_or(resource.properties.len());
        resource.properties.shift_insert(
            position,
            "ManagementConfig".to_string(),
            management_config,
        );
    }
    // What setup reports about protection; the control plane shows it and trusts nothing
    // else from it.
    if let Some(signing) = &options.stack_settings.signing {
        resource.properties.insert(
            "SigningFingerprint".to_string(),
            CfExpression::from(signing.fingerprint.as_str()),
        );
    }
    if !matches!(&input_values, CfExpression::Object(values) if values.is_empty()) {
        resource
            .properties
            .insert("InputValues".to_string(), input_values);
    }
    // The callback ignores this property. It exists only for its dependencies.
    if !conditional_dependencies.is_empty() {
        resource.properties.insert(
            "ConditionalDependencies".to_string(),
            CfExpression::list(conditional_dependencies),
        );
    }
    // Registration compares this with the value the control plane issued, so
    // a typo fails the install with a clear message instead of a later
    // AccessDenied. It is never copied to Outputs: CloudFormation does not
    // mask NoEcho values there.
    if template
        .parameters
        .contains_key(PARAM_MANAGEMENT_EXTERNAL_ID)
    {
        resource.properties.insert(
            PARAM_MANAGEMENT_EXTERNAL_ID.to_string(),
            CfExpression::ref_(PARAM_MANAGEMENT_EXTERNAL_ID),
        );
    }
    if let Some(base_platform) = options.target.base_platform() {
        resource.properties.insert(
            "BasePlatform".to_string(),
            CfExpression::from(base_platform.as_str()),
        );
    }
    if let Some(callback_url) = callback_url.filter(|value| !value.is_empty()) {
        resource.properties.insert(
            "CallbackUrl".to_string(),
            CfExpression::from(callback_url.to_string()),
        );
    }
    insert_resource(template, resource)
}

/// Reports that the stack started, so the setup owner can show progress
/// before the registration runs.
///
/// The resource has no dependencies and nothing depends on it, so
/// CloudFormation creates it as soon as the stack starts and deletes it when
/// the stack rolls back. It shares the registration's service token,
/// `Token` and callback URL so the same endpoint handles it.
fn add_setup_started_resource(
    template: &mut CfTemplate,
    service_token: CfExpression,
    callback_url: Option<&str>,
) -> Result<()> {
    let mut resource = CfResource::new(
        "DeploymentSetupStarted".to_string(),
        "AWS::CloudFormation::CustomResource".to_string(),
    );
    resource.properties = indexmap! {
        "ServiceToken".to_string() => service_token,
        "Operation".to_string() => CfExpression::from("setup-started"),
        "Token".to_string() => CfExpression::ref_(PARAM_TOKEN),
    };
    if let Some(callback_url) = callback_url.filter(|value| !value.is_empty()) {
        resource.properties.insert(
            "CallbackUrl".to_string(),
            CfExpression::from(callback_url.to_string()),
        );
    }
    insert_resource(template, resource)
}

fn add_outputs(
    template: &mut CfTemplate,
    setup_import_format_version: u32,
    management_config: Option<CfExpression>,
    stack_settings: CfExpression,
    options: &CloudFormationOptions<'_>,
    resources: &[RegistrationEntry],
) -> Result<()> {
    template.outputs.insert(
        OUTPUT_SOURCE_KIND.to_string(),
        output("Setup source kind.", CfExpression::from("cloudformation")),
    );
    if !matches!(options.registration, RegistrationMode::OutputsFallback) {
        template.outputs.insert(
            OUTPUT_DEPLOYMENT_ID.to_string(),
            output(
                "Registered deployment ID.",
                CfExpression::get_att("DeploymentRegistration", "DeploymentId"),
            ),
        );
    }
    template.outputs.insert(
        OUTPUT_RESOURCE_PREFIX.to_string(),
        output(
            "Stable physical resource prefix.",
            CfExpression::ref_("AWS::StackName"),
        ),
    );
    template.outputs.insert(
        OUTPUT_PLATFORM.to_string(),
        output(
            "Target platform.",
            CfExpression::from(options.target.deployment_platform().as_str()),
        ),
    );
    if let Some(base_platform) = options.target.base_platform() {
        template.outputs.insert(
            OUTPUT_BASE_PLATFORM.to_string(),
            output(
                "Base cloud platform for a Kubernetes deployment.",
                CfExpression::from(base_platform.as_str()),
            ),
        );
    }
    template.outputs.insert(
        OUTPUT_REGION.to_string(),
        output("AWS region.", CfExpression::ref_("AWS::Region")),
    );
    template.outputs.insert(
        OUTPUT_SETUP_TARGET.to_string(),
        output(
            "Setup target.",
            CfExpression::from(options.setup_target.clone()),
        ),
    );
    template.outputs.insert(
        OUTPUT_SETUP_FINGERPRINT.to_string(),
        output(
            "Setup compatibility fingerprint.",
            CfExpression::from(options.setup_fingerprint.clone()),
        ),
    );
    template.outputs.insert(
        OUTPUT_SETUP_IMPORT_FORMAT_VERSION.to_string(),
        output(
            "Setup registration payload format version.",
            CfExpression::from(setup_import_format_version),
        ),
    );
    template.outputs.insert(
        OUTPUT_SETUP_FINGERPRINT_VERSION.to_string(),
        output(
            "Setup fingerprint algorithm version.",
            CfExpression::from(options.setup_fingerprint_version),
        ),
    );
    template.outputs.insert(
        OUTPUT_MANAGEMENT_CONFIG.to_string(),
        output(
            "Deployment registration management configuration JSON.",
            json_output_value(management_config),
        ),
    );
    template.outputs.insert(
        OUTPUT_STACK_SETTINGS.to_string(),
        output(
            "Deployment registration settings JSON.",
            CfExpression::to_json_string(stack_settings),
        ),
    );
    add_resource_outputs(template, resources)?;
    Ok(())
}

fn json_output_value(value: Option<CfExpression>) -> CfExpression {
    match value {
        None => CfExpression::from("null"),
        Some(value) => CfExpression::to_json_string(value),
    }
}

/// One resource's registration entry, kept beside the gate that decides whether
/// the deployer wanted it.
///
/// The two registration paths need different forms of the same two pieces, so
/// the gate stays separate until each one renders it: the custom resource gates
/// the entry object, the Outputs fallback gates the entry's JSON text.
struct RegistrationEntry {
    /// Stack input id the deployer answers, or `None` when the resource is
    /// created unconditionally.
    enabled_when: Option<String>,
    entry: CfExpression,
}

impl RegistrationEntry {
    /// Gates a rendered value on this entry's input: a declined entry
    /// resolves to `AWS::NoValue`, which removes the element from its list.
    fn gated(&self, value: CfExpression) -> CfExpression {
        enabled::when_enabled(
            self.enabled_when.as_deref(),
            value,
            CfExpression::no_value(),
        )
    }

    /// Element for the custom resource's `Resources` property.
    fn custom_resource_element(&self) -> CfExpression {
        self.gated(self.entry.clone())
    }

    /// The entry's JSON text for the Outputs fallback, gated so a declined entry
    /// resolves to `AWS::NoValue`.
    ///
    /// The JSON text sits *inside* the gate on purpose. Gating the value before
    /// rendering it serializes a declined entry as the literal `null`, which is the
    /// bug this construction exists to avoid.
    fn outputs_element(&self) -> CfExpression {
        self.gated(CfExpression::to_json_string(self.entry.clone()))
    }
}

/// Renders a chunk of entries as the JSON array text a stack output carries.
///
/// With no gated entry this is `Fn::ToJsonString` over the whole list, which
/// keeps an ungated stack's output unchanged on re-apply.
///
/// Once any entry is gated that no longer works. `Fn::ToJsonString` does not
/// honour `AWS::NoValue`: a declined entry survives as a literal `null`, and
/// registration runs the typed importer over every element it receives, so the
/// null fails deserialization rather than being skipped. `Fn::Join` does drop
/// `AWS::NoValue` elements — without leaving a stray delimiter, and collapsing
/// to `[]` when every entry is declined — so gated chunks convert each entry to
/// JSON text on its own and join the array together.
fn resources_json(entries: &[RegistrationEntry]) -> CfExpression {
    if entries.iter().all(|entry| entry.enabled_when.is_none()) {
        return CfExpression::to_json_string(CfExpression::list(
            entries.iter().map(|entry| entry.entry.clone()),
        ));
    }

    CfExpression::join(
        "",
        CfExpression::list([
            CfExpression::from("["),
            CfExpression::join(
                ",",
                CfExpression::list(entries.iter().map(RegistrationEntry::outputs_element)),
            ),
            CfExpression::from("]"),
        ]),
    )
}

fn add_resource_outputs(template: &mut CfTemplate, entries: &[RegistrationEntry]) -> Result<()> {
    let chunks = chunk_registration_entries(entries)?;
    if STANDARD_OUTPUT_COUNT + chunks.len() > CLOUDFORMATION_MAX_OUTPUTS {
        return Err(AlienError::new(ErrorData::OperationNotSupported {
            operation: "generate_cloudformation_template".to_string(),
            reason: format!(
                "CloudFormation Outputs fallback needs {} resource chunks, exceeding the {} output limit",
                chunks.len(),
                CLOUDFORMATION_MAX_OUTPUTS
            ),
        }));
    }

    if chunks.len() == 1 {
        let chunk = chunks.into_iter().next().expect("one chunk");
        let value = if chunk.is_empty() {
            CfExpression::from("[]")
        } else {
            resources_json(chunk)
        };
        template.outputs.insert(
            OUTPUT_RESOURCES.to_string(),
            output("Deployment registration resources JSON.", value),
        );
        return Ok(());
    }

    for (index, chunk) in chunks.into_iter().enumerate() {
        template.outputs.insert(
            format!("{OUTPUT_RESOURCES}{index}"),
            output(
                "Deployment registration resources JSON chunk. Reassemble chunks in numeric suffix order.",
                resources_json(chunk),
            ),
        );
    }

    Ok(())
}

fn empty_object() -> CfExpression {
    CfExpression::Object(IndexMap::new())
}

fn kubernetes_cluster_namespace(stack: &Stack) -> Option<String> {
    stack.resources().find_map(|(_resource_id, entry)| {
        entry
            .config
            .downcast_ref::<KubernetesCluster>()
            .map(|cluster| cluster.namespace.clone())
    })
}

/// Splits entries into contiguous groups that each stay under the per-output
/// byte budget, sized against the JSON text an entry renders to.
fn chunk_registration_entries(entries: &[RegistrationEntry]) -> Result<Vec<&[RegistrationEntry]>> {
    if entries.is_empty() {
        return Ok(vec![&[]]);
    }

    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut current_len = 2usize;

    for (index, entry) in entries.iter().enumerate() {
        let item_len = serde_json::to_string(&entry.entry)
            .map_err(|error| {
                AlienError::new(ErrorData::JsonSerializationFailed {
                    reason: format!(
                        "failed to estimate CloudFormation Outputs resource chunk size: {error}"
                    ),
                })
            })?
            .len();
        let is_first_in_chunk = index == start;
        let separator_len = usize::from(!is_first_in_chunk);
        if !is_first_in_chunk
            && current_len + separator_len + item_len > OUTPUT_RESOURCES_CHUNK_BYTES
        {
            chunks.push(&entries[start..index]);
            start = index;
            current_len = 2 + item_len;
            continue;
        }

        current_len += separator_len + item_len;
    }

    chunks.push(&entries[start..]);

    Ok(chunks)
}

fn deployment_model_for(target: CloudFormationTarget) -> DeploymentModel {
    if target.is_kubernetes() {
        DeploymentModel::Pull
    } else {
        DeploymentModel::Push
    }
}

fn deployment_model_expression(target: CloudFormationTarget) -> CfExpression {
    match deployment_model_for(target) {
        DeploymentModel::Pull => CfExpression::from("pull"),
        DeploymentModel::Push => CfExpression::from("push"),
    }
}

fn stack_settings_expression(
    target: CloudFormationTarget,
    stack: &Stack,
    settings: &StackSettings,
    kubernetes_namespace: Option<CfExpression>,
    supports_custom_domain: bool,
    bindings_only: bool,
    profile: alien_core::SetupConfigurationProfile,
) -> CfExpression {
    // A protected install registers as protected: the fingerprint it pins (the parameter
    // allows only that value) and the channel it was signed for.
    let signing = settings.signing.as_ref().map(|signing| {
        (
            "signing",
            CfExpression::object([
                (
                    "fingerprint",
                    CfExpression::ref_(SIGNING_FINGERPRINT_PARAMETER),
                ),
                ("channel", CfExpression::from(signing.channel.as_str())),
            ]),
        )
    });
    if bindings_only {
        return CfExpression::object(
            [
                ("deploymentModel", deployment_model_expression(target)),
                ("updates", CfExpression::from("approval-required")),
                ("telemetry", CfExpression::from("off")),
                ("heartbeats", CfExpression::from("on")),
            ]
            .into_iter()
            .chain(signing),
        );
    }
    let operation = |parameter, default: &str| {
        if profile == alien_core::SetupConfigurationProfile::Advanced {
            CfExpression::ref_(parameter)
        } else {
            CfExpression::from(default)
        }
    };
    let mut values = vec![
        ("deploymentModel", deployment_model_expression(target)),
        ("endpointAccess", CfExpression::ref_(PARAM_ENDPOINT_ACCESS)),
        (
            "updates",
            operation(PARAM_UPDATES_MODE, updates_mode(settings.updates)),
        ),
        (
            "telemetry",
            operation(PARAM_TELEMETRY_MODE, telemetry_mode(settings.telemetry)),
        ),
        (
            "heartbeats",
            operation(PARAM_HEARTBEATS_MODE, heartbeats_mode(settings.heartbeats)),
        ),
        (
            "network",
            network_expression(stack, settings.network.as_ref(), target),
        ),
    ];
    if settings.setup_management == alien_core::SetupManagement::Automatic {
        values.push(("setupManagement", CfExpression::from("automatic")));
    }
    if supports_custom_domain {
        values.push(("domains", domains_expression(stack, target)));
    }
    if target.is_kubernetes() {
        values.push((
            "kubernetes",
            kubernetes_settings_expression(settings.kubernetes.as_ref(), kubernetes_namespace),
        ));
    }
    if let Some(compute) = compute_settings_expression(stack, settings.compute.as_ref()) {
        values.push(("compute", compute));
    }
    values.extend(signing);
    CfExpression::object(values)
}

fn kubernetes_settings_expression(
    settings: Option<&KubernetesSettings>,
    namespace: Option<CfExpression>,
) -> CfExpression {
    let mut expression = default_kubernetes_settings_expression();

    if let Some(settings) = settings {
        let value = serde_json::to_value(settings)
            .expect("serializing Kubernetes stack settings should not fail");
        merge_cf_expression(&mut expression, cf_expression_from_json(value));
    }

    if let Some(namespace) = namespace {
        set_kubernetes_namespace_expression(&mut expression, namespace);
    }

    expression
}

fn default_kubernetes_settings_expression() -> CfExpression {
    CfExpression::object([
        (
            "cluster",
            CfExpression::object([
                ("ownership", CfExpression::from("managed")),
                ("namespace", CfExpression::from("default")),
            ]),
        ),
        (
            "exposure",
            CfExpression::if_(
                CONDITION_HAS_DOMAIN_NAME,
                custom_domain_kubernetes_exposure_expression(),
                generated_load_balancer_kubernetes_exposure_expression(),
            ),
        ),
    ])
}

fn generated_load_balancer_kubernetes_exposure_expression() -> CfExpression {
    CfExpression::object([
        ("mode", CfExpression::from("generated")),
        ("route", aws_alb_kubernetes_route_expression()),
        (
            "certificate",
            CfExpression::object([("mode", CfExpression::from("none"))]),
        ),
    ])
}

fn custom_domain_kubernetes_exposure_expression() -> CfExpression {
    CfExpression::object([
        ("mode", CfExpression::from("custom")),
        ("domain", CfExpression::ref_(PARAM_DOMAIN_NAME)),
        ("route", aws_alb_kubernetes_route_expression()),
        (
            "certificate",
            CfExpression::object([
                ("mode", CfExpression::from("awsAcmArn")),
                ("certificateArn", CfExpression::ref_(PARAM_CERTIFICATE_ARN)),
            ]),
        ),
    ])
}

fn aws_alb_kubernetes_route_expression() -> CfExpression {
    CfExpression::object([
        ("routeApi", CfExpression::from("ingress")),
        ("controller", CfExpression::from("eks.amazonaws.com/alb")),
        ("ingressClassName", CfExpression::from("alb")),
        ("labels", empty_object()),
        ("annotations", empty_object()),
        (
            "provider",
            CfExpression::object([
                ("provider", CfExpression::from("awsAlb")),
                ("scheme", CfExpression::from("internet-facing")),
                ("targetType", CfExpression::from("ip")),
                ("subnetIds", CfExpression::list([])),
            ]),
        ),
    ])
}

fn set_kubernetes_namespace_expression(expression: &mut CfExpression, namespace: CfExpression) {
    let CfExpression::Object(root) = expression else {
        return;
    };
    let cluster = root
        .entry("cluster".to_string())
        .or_insert_with(|| CfExpression::object([("ownership", CfExpression::from("managed"))]));
    let CfExpression::Object(cluster) = cluster else {
        *cluster = CfExpression::object([
            ("ownership", CfExpression::from("managed")),
            ("namespace", namespace),
        ]);
        return;
    };
    cluster.insert("namespace".to_string(), namespace);
}

fn merge_cf_expression(base: &mut CfExpression, overlay: CfExpression) {
    if is_cloudformation_intrinsic(base) || is_cloudformation_intrinsic(&overlay) {
        *base = overlay;
        return;
    }

    match (base, overlay) {
        (CfExpression::Object(base), CfExpression::Object(overlay)) => {
            for (key, value) in overlay {
                match base.get_mut(&key) {
                    Some(existing) => merge_cf_expression(existing, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

fn is_cloudformation_intrinsic(expression: &CfExpression) -> bool {
    let CfExpression::Object(values) = expression else {
        return false;
    };
    values
        .keys()
        .any(|key| key == "Ref" || key.starts_with("Fn::"))
}

fn cf_expression_from_json(value: Value) -> CfExpression {
    match value {
        Value::Null => CfExpression::Null,
        Value::Bool(value) => CfExpression::Bool(value),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                CfExpression::Integer(value)
            } else {
                CfExpression::Number(
                    number
                        .as_f64()
                        .expect("serde_json numbers should be representable as f64"),
                )
            }
        }
        Value::String(value) => CfExpression::String(value),
        Value::Array(values) => {
            CfExpression::List(values.into_iter().map(cf_expression_from_json).collect())
        }
        Value::Object(values) => CfExpression::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, cf_expression_from_json(value)))
                .collect(),
        ),
    }
}

fn network_expression(
    stack: &Stack,
    network: Option<&NetworkSettings>,
    target: CloudFormationTarget,
) -> CfExpression {
    match network {
        None => CfExpression::no_value(),
        Some(
            NetworkSettings::UseDefault
            | NetworkSettings::Create { .. }
            | NetworkSettings::ByoVpcAws { .. },
        ) => CfExpression::if_(
            CONDITION_NETWORK_MODE_CREATE,
            CfExpression::object([
                ("type", CfExpression::from("create")),
                (
                    "cidr",
                    CfExpression::if_(
                        CONDITION_HAS_VPC_CIDR,
                        CfExpression::ref_(PARAM_VPC_CIDR),
                        CfExpression::no_value(),
                    ),
                ),
                (
                    "availability_zones",
                    CfExpression::ref_(PARAM_AVAILABILITY_ZONES),
                ),
            ]),
            {
                let byo = CfExpression::object([
                    ("type", CfExpression::from("byo-vpc-aws")),
                    ("vpc_id", CfExpression::ref_(PARAM_VPC_ID)),
                    (
                        "public_subnet_ids",
                        list_parameter_value(PARAM_PUBLIC_SUBNET_IDS),
                    ),
                    (
                        "private_subnet_ids",
                        list_parameter_value(PARAM_PRIVATE_SUBNET_IDS),
                    ),
                    (
                        "security_group_ids",
                        list_parameter_value(PARAM_SECURITY_GROUP_IDS),
                    ),
                ]);
                if restricts_network_mode(stack, target) {
                    byo
                } else {
                    CfExpression::if_(
                        CONDITION_NETWORK_MODE_USE_EXISTING,
                        byo,
                        CfExpression::object([("type", CfExpression::from("use-default"))]),
                    )
                }
            },
        ),
        Some(NetworkSettings::ByoVpcGcp { .. } | NetworkSettings::ByoVnetAzure { .. }) => {
            CfExpression::no_value()
        }
    }
}

fn domains_expression(stack: &Stack, target: CloudFormationTarget) -> CfExpression {
    let domain = CfExpression::object([
        ("domain", CfExpression::ref_(PARAM_DOMAIN_NAME)),
        (
            "certificate",
            CfExpression::object([(
                "aws",
                CfExpression::object([(
                    "certificateArn",
                    CfExpression::ref_(PARAM_CERTIFICATE_ARN),
                )]),
            )]),
        ),
    ]);
    let custom_domains = if target.is_kubernetes() {
        CfExpression::object([("default", domain)])
    } else {
        let ids = public_http_resource_ids(stack);
        let mut selected =
            CfExpression::object([(ids.last().expect("public resource").clone(), domain.clone())]);
        for (index, id) in ids.iter().enumerate().rev().skip(1) {
            selected = CfExpression::if_(
                format!("CustomDomainResource{index}"),
                CfExpression::object([(id.clone(), domain.clone())]),
                selected,
            );
        }
        selected
    };
    CfExpression::if_(
        CONDITION_HAS_DOMAIN_NAME,
        CfExpression::object([("customDomains", custom_domains)]),
        CfExpression::no_value(),
    )
}

/// `None` for Kubernetes targets: the property is left out of the registration
/// because CloudFormation rejects `null` values in templates.
fn management_config_expression(target: CloudFormationTarget) -> Option<CfExpression> {
    if target.is_kubernetes() {
        return None;
    }

    Some(CfExpression::object([
        ("platform", CfExpression::from("aws")),
        (
            "managingRoleArn",
            CfExpression::ref_(PARAM_MANAGING_ROLE_ARN),
        ),
    ]))
}

fn string_parameter(
    description: &str,
    default: Option<String>,
    allowed_values: Option<Vec<CfExpression>>,
    no_echo: bool,
) -> CfParameter {
    CfParameter {
        parameter_type: "String".to_string(),
        description: Some(description.to_string()),
        default: default.map(CfExpression::from),
        allowed_values,
        allowed_pattern: None,
        constraint_description: None,
        min_length: None,
        max_length: None,
        min_value: None,
        max_value: None,
        no_echo: no_echo.then_some(true),
    }
}

/// A free-text `String` parameter whose value is inserted into JSON text (the
/// registration payload), so it must not hold a character JSON would escape.
fn text_parameter(description: &str, default: Option<String>) -> CfParameter {
    CfParameter {
        allowed_pattern: Some(JSON_SAFE_TEXT_PATTERN.to_string()),
        constraint_description: Some(JSON_SAFE_TEXT_CONSTRAINT.to_string()),
        ..string_parameter(description, default, None, false)
    }
}

fn number_parameter(
    description: &str,
    default: u32,
    allowed_values: Option<Vec<CfExpression>>,
) -> CfParameter {
    CfParameter {
        parameter_type: "Number".to_string(),
        description: Some(description.to_string()),
        default: Some(CfExpression::from(default)),
        allowed_values,
        allowed_pattern: None,
        constraint_description: None,
        min_length: None,
        max_length: None,
        min_value: None,
        max_value: None,
        no_echo: None,
    }
}

/// A list of IDs or CIDRs. Every list is inserted into the registration
/// payload's JSON text; CloudFormation applies the pattern to each entry.
fn comma_list_parameter(description: &str, default: Vec<String>) -> CfParameter {
    CfParameter {
        parameter_type: "CommaDelimitedList".to_string(),
        description: Some(description.to_string()),
        default: Some(CfExpression::from(default.join(","))),
        allowed_values: None,
        allowed_pattern: Some(JSON_SAFE_TEXT_PATTERN.to_string()),
        constraint_description: Some(format!("each entry {JSON_SAFE_TEXT_CONSTRAINT}")),
        min_length: None,
        max_length: None,
        min_value: None,
        max_value: None,
        no_echo: None,
    }
}

fn equals_ref(parameter: &str, value: &str) -> CfExpression {
    CfExpression::equals(CfExpression::ref_(parameter), CfExpression::from(value))
}

fn condition_ref(condition: &str) -> CfExpression {
    CfExpression::object([("Condition", CfExpression::from(condition))])
}

fn output(description: &str, value: CfExpression) -> CfOutput {
    CfOutput {
        description: Some(description.to_string()),
        value,
        export: None,
    }
}

fn updates_mode(mode: UpdatesMode) -> &'static str {
    match mode {
        UpdatesMode::Auto => "auto",
        UpdatesMode::ApprovalRequired => "approval-required",
    }
}

fn telemetry_mode(mode: TelemetryMode) -> &'static str {
    match mode {
        TelemetryMode::Off => "off",
        TelemetryMode::Auto => "auto",
        TelemetryMode::ApprovalRequired => "approval-required",
    }
}

fn heartbeats_mode(mode: HeartbeatsMode) -> &'static str {
    match mode {
        HeartbeatsMode::Off => "off",
        HeartbeatsMode::On => "on",
    }
}

fn network_mode_default(network: Option<&NetworkSettings>) -> &'static str {
    match network {
        Some(NetworkSettings::ByoVpcAws { .. }) => "use-existing",
        Some(NetworkSettings::UseDefault) => "use-default",
        None | Some(NetworkSettings::Create { .. }) => "create-new",
        Some(NetworkSettings::ByoVpcGcp { .. } | NetworkSettings::ByoVnetAzure { .. }) => {
            "create-new"
        }
    }
}

#[derive(Debug)]
struct NetworkParameterDefaults {
    cidr: Option<String>,
    availability_zones: u8,
    vpc_id: Option<String>,
    public_subnet_ids: Vec<String>,
    private_subnet_ids: Vec<String>,
    security_group_ids: Vec<String>,
}

impl NetworkParameterDefaults {
    fn from_settings(network: Option<&NetworkSettings>) -> Self {
        match network {
            None => Self::auto(),
            Some(NetworkSettings::UseDefault) => Self { ..Self::auto() },
            Some(NetworkSettings::Create {
                cidr,
                availability_zones,
            }) => Self {
                cidr: cidr.clone(),
                availability_zones: *availability_zones,
                ..Self::auto()
            },
            Some(NetworkSettings::ByoVpcAws {
                vpc_id,
                public_subnet_ids,
                private_subnet_ids,
                security_group_ids,
            }) => Self {
                vpc_id: Some(vpc_id.clone()),
                public_subnet_ids: public_subnet_ids.clone(),
                private_subnet_ids: private_subnet_ids.clone(),
                security_group_ids: security_group_ids.clone(),
                ..Self::auto()
            },
            Some(NetworkSettings::ByoVpcGcp { .. } | NetworkSettings::ByoVnetAzure { .. }) => {
                Self::auto()
            }
        }
    }

    fn auto() -> Self {
        Self {
            cidr: None,
            availability_zones: 2,
            vpc_id: None,
            public_subnet_ids: vec![],
            private_subnet_ids: vec![],
            security_group_ids: vec![],
        }
    }
}

#[derive(Debug)]
struct DomainParameterDefaults {
    resource_id: Option<String>,
    domain_name: Option<String>,
    certificate_arn: Option<String>,
}

impl DomainParameterDefaults {
    fn from_settings(domains: Option<&DomainSettings>) -> Self {
        let Some(domains) = domains else {
            return Self::empty();
        };
        let Some(custom_domains) = &domains.custom_domains else {
            return Self::empty();
        };
        let Some((resource_id, domain)) = custom_domains.iter().min_by_key(|(id, _)| *id) else {
            return Self::empty();
        };

        Self {
            resource_id: Some(resource_id.clone()),
            domain_name: Some(domain.domain.clone()),
            certificate_arn: domain
                .certificate
                .aws
                .as_ref()
                .map(|certificate| certificate.certificate_arn.clone()),
        }
    }

    fn empty() -> Self {
        Self {
            resource_id: None,
            domain_name: None,
            certificate_arn: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::{PermissionProfile, Resource, ResourceRef};

    #[test]
    fn a_fixed_count_is_never_offered_below_one() {
        let range = |min, max| alien_core::ComputeChoiceRange {
            min,
            max,
            default: min,
        };
        let fixed = |min, max| CapacityGroupScalePolicy::Fixed {
            machines: range(min, max),
        };
        assert_eq!(fixed_machine_bounds(&fixed(0, 5)), (1, 5));
        assert_eq!(fixed_machine_bounds(&fixed(2, 5)), (2, 5));
        let autoscale = CapacityGroupScalePolicy::Autoscale {
            min: range(0, 3),
            max: range(0, 4),
        };
        assert_eq!(fixed_machine_bounds(&autoscale), (1, 3));
    }

    #[test]
    fn resource_parameters_do_not_require_a_matching_aws_machine() {
        let container = Container::new("api".into())
            .code(alien_core::ContainerCode::Image {
                image: "nginx:alpine".into(),
            })
            .cpu(alien_core::ResourceSpec {
                min: "1".into(),
                desired: "1".into(),
            })
            .memory(alien_core::ResourceSpec {
                min: "1Gi".into(),
                desired: "1Gi".into(),
            })
            .ephemeral_storage("60Ti".into())
            .permissions("app".into())
            .build();
        let stack = Stack::new("stack".into())
            .add(container, ResourceLifecycle::Live)
            .build();
        let mut template = CfTemplate::default();
        add_container_resource_parameters(&mut template, &stack, None)
            .expect("Kubernetes workload sizes must not be constrained by AWS machines");
    }

    #[test]
    fn conflicting_container_parameter_names_fail_instead_of_sharing_values() {
        let mut stack = Stack::new("stack".into()).build();
        for id in ["api-1", "api1"] {
            let mut container = Container::new(id.into())
                .code(alien_core::ContainerCode::Image {
                    image: "nginx:alpine".into(),
                })
                .cpu(alien_core::ResourceSpec {
                    min: "1".into(),
                    desired: "1".into(),
                })
                .memory(alien_core::ResourceSpec {
                    min: "1Gi".into(),
                    desired: "1Gi".into(),
                })
                .permissions("app".into())
                .build();
            container.resource_choices = Some(alien_core::ContainerResourceChoices {
                cpu: Some(alien_core::ResourceChoiceRange {
                    min: "1".into(),
                    max: "4".into(),
                    default: "1".into(),
                }),
                memory: None,
            });
            stack.resources.insert(
                id.into(),
                alien_core::ResourceEntry {
                    config: Resource::new(container),
                    lifecycle: ResourceLifecycle::Live,
                    dependencies: vec![],
                    display_name: None,
                    description: None,
                    remote_access: false,
                    enabled_when: None,
                },
            );
        }
        let mut template = CfTemplate::default();
        let error = add_container_resource_parameters(&mut template, &stack, None)
            .expect_err("ambiguous parameter names cannot be installed");
        assert!(error.message.contains("duplicate CloudFormation parameter"));
    }

    fn node_dependency_fixture() -> (Stack, IndexMap<String, Vec<String>>, CfTemplate) {
        let mut stack = Stack::new("example".to_string())
            .add(
                ComputeCluster::new("compute".to_string())
                    .node_permissions(
                        PermissionProfile::new().resource("objects", ["storage/data-read"]),
                    )
                    .build(),
                ResourceLifecycle::Frozen,
            )
            .add(
                Storage::new("objects".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .add(
                Storage::new("ordinary".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        stack.resources.get_mut("compute").unwrap().dependencies = vec![
            ResourceRef::new(Storage::RESOURCE_TYPE, "objects"),
            ResourceRef::new(Storage::RESOURCE_TYPE, "ordinary"),
        ];
        let ids = indexmap! {
            "compute".to_string() => vec!["NodeRole".to_string(), "NodePolicy".to_string()],
            "objects".to_string() => vec!["Bucket".to_string()],
            "ordinary".to_string() => vec!["OtherBucket".to_string()],
        };
        let mut template = CfTemplate::default();
        for (id, kind) in [
            ("NodeRole", "AWS::IAM::Role"),
            ("NodePolicy", "AWS::IAM::Policy"),
            ("Bucket", "AWS::S3::Bucket"),
            ("OtherBucket", "AWS::S3::Bucket"),
        ] {
            template.resources.insert(
                id.to_string(),
                CfResource::new(id.to_string(), kind.to_string()),
            );
        }
        let policy = template.resources.get_mut("NodePolicy").unwrap();
        policy.properties.insert(
            "Roles".to_string(),
            CfExpression::list([CfExpression::ref_("NodeRole")]),
        );
        policy.properties.insert(
            "PolicyDocument".to_string(),
            CfExpression::object([
                ("Version", CfExpression::from("2012-10-17")),
                (
                    "Statement",
                    CfExpression::list([CfExpression::object([
                        ("Effect", CfExpression::from("Allow")),
                        ("Action", CfExpression::from("s3:GetObject")),
                        ("Resource", CfExpression::get_att("Bucket", "Arn")),
                    ])]),
                ),
            ]),
        );
        (stack, ids, template)
    }

    #[test]
    fn node_storage_order_is_projected_without_changing_policy_or_executor_edges() {
        for location in ["managed", "gated", "external"] {
            let (stack, mut ids, mut template) = node_dependency_fixture();
            let target = if location == "gated" {
                template.resources.get_mut("Bucket").unwrap().condition =
                    Some("Enabled".to_string());
                template.resources.get_mut("NodePolicy").unwrap().condition =
                    Some("Enabled".to_string());
                CfExpression::if_(
                    "Enabled",
                    CfExpression::get_att("Bucket", "Arn"),
                    CfExpression::no_value(),
                )
            } else if location == "external" {
                template.resources.shift_remove("Bucket");
                ids.shift_remove("objects");
                CfExpression::from("arn:aws:s3:::existing-objects/*")
            } else {
                CfExpression::get_att("Bucket", "Arn")
            };
            let CfExpression::Object(document) = template
                .resources
                .get_mut("NodePolicy")
                .unwrap()
                .properties
                .get_mut("PolicyDocument")
                .unwrap()
            else {
                panic!("policy document")
            };
            let CfExpression::List(statements) = document.get_mut("Statement").unwrap() else {
                panic!("statements")
            };
            let CfExpression::Object(statement) = &mut statements[0] else {
                panic!("statement")
            };
            statement.insert("Resource".to_string(), target);
            let policy = template.resources["NodePolicy"].clone();
            let dependencies = stack.resources["compute"].dependencies.clone();
            apply_resource_dependencies(&stack, &ids, &mut template);
            for id in ["NodeRole", "NodePolicy"] {
                assert_eq!(
                    template.resources[id].depends_on,
                    vec!["OtherBucket".to_string()]
                );
            }
            assert_eq!(
                template.resources["NodePolicy"].properties,
                policy.properties
            );
            assert_eq!(template.resources["NodePolicy"].condition, policy.condition);
            assert_eq!(stack.resources["compute"].dependencies, dependencies);
            let once = template.clone();
            apply_resource_dependencies(&stack, &ids, &mut template);
            assert_eq!(template, once);
        }
    }

    #[test]
    fn ordinary_or_invalid_node_targets_keep_physical_dependencies() {
        for case in [
            "no-profile",
            "empty",
            "other-target",
            "wrong-ref-type",
            "wrong-target-type",
            "missing",
            "mismatched-id",
            "non-node",
        ] {
            let (mut stack, ids, mut template) = node_dependency_fixture();
            match case {
                "no-profile" => {
                    stack
                        .resources
                        .get_mut("compute")
                        .unwrap()
                        .config
                        .downcast_mut::<ComputeCluster>()
                        .unwrap()
                        .node_permissions = None
                }
                "empty" => stack
                    .resources
                    .get_mut("compute")
                    .unwrap()
                    .config
                    .downcast_mut::<ComputeCluster>()
                    .unwrap()
                    .node_permissions
                    .as_mut()
                    .unwrap()
                    .0
                    .get_mut("objects")
                    .unwrap()
                    .clear(),
                "other-target" => {
                    stack
                        .resources
                        .get_mut("compute")
                        .unwrap()
                        .config
                        .downcast_mut::<ComputeCluster>()
                        .unwrap()
                        .node_permissions =
                        Some(PermissionProfile::new().resource("elsewhere", ["storage/data-read"]))
                }
                "wrong-ref-type" => {
                    stack.resources.get_mut("compute").unwrap().dependencies[0] =
                        ResourceRef::new(ComputeCluster::RESOURCE_TYPE, "objects")
                }
                "wrong-target-type" => {
                    stack.resources.get_mut("objects").unwrap().config =
                        Resource::new(ComputeCluster::new("objects".to_string()).build())
                }
                "missing" => {
                    stack.resources.shift_remove("objects");
                }
                "mismatched-id" => {
                    stack.resources.get_mut("objects").unwrap().config =
                        Resource::new(Storage::new("different".to_string()).build())
                }
                "non-node" => {
                    stack.resources.get_mut("compute").unwrap().config =
                        Resource::new(Storage::new("compute".to_string()).build())
                }
                _ => unreachable!(),
            }
            apply_resource_dependencies(&stack, &ids, &mut template);
            for id in ["NodeRole", "NodePolicy"] {
                assert_eq!(
                    template.resources[id].depends_on,
                    vec!["Bucket".to_string(), "OtherBucket".to_string()],
                    "{case}"
                );
            }
        }
    }

    #[test]
    fn quotes_yaml_1_1_boolean_like_strings_in_object_values() {
        let yaml = "Properties:\n  StackSettings:\n    telemetry: off\n    heartbeats: on\n  AllowedValues:\n  - off\n  - on\n  Label: only-on-request\n";

        assert_eq!(
            quote_yaml_1_1_mode_scalars(yaml),
            "Properties:\n  StackSettings:\n    telemetry: \"off\"\n    heartbeats: \"on\"\n  AllowedValues:\n  - \"off\"\n  - \"on\"\n  Label: only-on-request\n"
        );
    }

    #[test]
    fn merge_replaces_intrinsic_expression_with_structured_overlay() {
        let mut base = CfExpression::object([(
            "exposure",
            CfExpression::if_(
                CONDITION_HAS_DOMAIN_NAME,
                CfExpression::object([("mode", CfExpression::from("custom"))]),
                CfExpression::object([("mode", CfExpression::from("generated"))]),
            ),
        )]);
        let overlay = CfExpression::object([(
            "exposure",
            CfExpression::object([
                ("mode", CfExpression::from("generated")),
                (
                    "certificate",
                    CfExpression::object([("mode", CfExpression::from("none"))]),
                ),
            ]),
        )]);

        merge_cf_expression(&mut base, overlay);

        let CfExpression::Object(root) = base else {
            panic!("merged expression should remain an object");
        };
        let exposure = root
            .get("exposure")
            .expect("merged settings should keep exposure");
        let CfExpression::Object(exposure) = exposure else {
            panic!("exposure should be the structured overlay");
        };
        assert_eq!(exposure.get("mode"), Some(&CfExpression::from("generated")));
        assert!(
            !exposure.contains_key("Fn::If"),
            "intrinsic and structured object keys must not be merged"
        );
    }

    #[test]
    fn merge_replaces_structured_expression_with_intrinsic_overlay() {
        let mut base = CfExpression::object([(
            "network",
            CfExpression::object([("type", CfExpression::from("use-default"))]),
        )]);
        let overlay = CfExpression::object([(
            "network",
            CfExpression::if_(
                CONDITION_NETWORK_MODE_CREATE,
                CfExpression::object([("type", CfExpression::from("create"))]),
                CfExpression::no_value(),
            ),
        )]);

        merge_cf_expression(&mut base, overlay);

        let CfExpression::Object(root) = base else {
            panic!("merged expression should remain an object");
        };
        let network = root
            .get("network")
            .expect("merged settings should keep network");
        assert!(
            is_cloudformation_intrinsic(network),
            "intrinsic overlay should replace the structured base"
        );
    }
}

#[cfg(test)]
mod unverifiable_code_tests {
    use super::*;

    fn function(code: CfExpression) -> CfTemplate {
        let mut template = CfTemplate::default();
        let mut function = CfResource::new("Fn".to_string(), "AWS::Lambda::Function".to_string());
        function.properties.insert("Code".to_string(), code);
        template.resources.insert("Fn".to_string(), function);
        template
    }

    fn reason(template: &CfTemplate) -> String {
        refuse_unverifiable_code(template)
            .expect_err("a protected template must refuse this")
            .message
    }

    #[test]
    fn inline_code_and_digest_images_pass() {
        refuse_unverifiable_code(&function(CfExpression::object([(
            "ZipFile",
            CfExpression::from("def handler(e, c): pass"),
        )])))
        .expect("inline code is in the template");
        refuse_unverifiable_code(&function(CfExpression::object([(
            "ImageUri",
            CfExpression::sub("1.dkr.ecr.${AWS::Region}.amazonaws.com/v@sha256:00"),
        )])))
        .expect("an image by digest is pinned by the template");
    }

    #[test]
    fn code_from_s3_is_refused() {
        let template = function(CfExpression::object([
            ("S3Bucket", CfExpression::from("bucket")),
            ("S3Key", CfExpression::from("code.zip")),
        ]));
        assert!(reason(&template).contains("takes its code from S3Bucket"));
    }

    #[test]
    fn images_by_tag_are_refused() {
        let template = function(CfExpression::object([(
            "ImageUri",
            CfExpression::from("1.dkr.ecr.us-east-1.amazonaws.com/v:latest"),
        )]));
        assert!(reason(&template).contains("not pinned by digest"));
    }

    #[test]
    fn transforms_and_nested_stacks_are_refused() {
        let mut template = CfTemplate {
            transform: vec!["AWS::Serverless-2016-10-31".to_string()],
            ..CfTemplate::default()
        };
        assert!(reason(&template).contains("transforms"));
        template.transform.clear();
        template.resources.insert(
            "Nested".to_string(),
            CfResource::new(
                "Nested".to_string(),
                "AWS::CloudFormation::Stack".to_string(),
            ),
        );
        assert!(reason(&template).contains("AWS::CloudFormation::Stack"));
    }
}
