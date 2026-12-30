//! Top-level Terraform module generator.
//!
//! Splits the rendered module into one `.tf` file per Alien stack resource,
//! plus the supporting `versions.tf` / `variables.tf` / `providers.tf` /
//! `locals.tf` / `registration.tf` / `outputs.tf`. Mapping between `alien.ts`
//! resource ids and `.tf` files is 1:1 \u2014 reviewers find "what does the
//! `data` storage actually become" by opening `data.tf`.
//!
//! Every HCL token flows through `hcl-rs`'s formatter; output is
//! `terraform fmt`-clean (a best-effort `terraform fmt -recursive` pass at
//! the end aligns equals signs and similar polish).
//!
//! The K8s identity overlay (IRSA / Workload Identity / UAMI) is applied
//! after per-resource emitters when [`TerraformTarget::is_kubernetes`] is
//! true. See [`crate::k8s_identity`] (placeholder \u2014 lands under T9).

use crate::{
    block::{attr, block, data_block, nested, resource_block},
    emitter::TfFragment,
    expr,
    naming::resource_labels,
    registry::TfRegistry,
    target::TerraformTarget,
    verified_setup,
};
use alien_core::{
    import::{setup_import_format_version_for_platform, EmitContext},
    DeploymentModel, ErrorData, HeartbeatsMode, KubernetesCertificateMode,
    KubernetesExposureSettings, KubernetesSettings, Kv, Network, NetworkSettings, RemoteBindings,
    RemoteStackManagement, ResourceLifecycle, Result, Sandbox, SetupFormat, Stack,
    StackInputDefaultValue, StackInputDefinition, StackInputKind, StackInputProvider,
    StackInputValidation, StackSettings, TelemetryMode, UpdatesMode,
};
use alien_error::{AlienError, Context, IntoAlienError};
use alien_permissions::generators::signing_limits;
use hcl::{
    expr::Expression,
    structure::{Block, BlockLabel, Body, Structure},
    Identifier,
};
use indexmap::IndexMap;
use std::collections::{BTreeMap, HashSet};

/// Generated Terraform module \u2014 one `.tf` file per Alien stack resource
/// plus the supporting framework (`versions.tf` / `variables.tf` /
/// `providers.tf` / `locals.tf` / `registration.tf` / `outputs.tf` / `README.md`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleFiles {
    /// Path -> contents, in render order. Iterating the module preserves
    /// the natural reading order: `versions.tf` first, per-resource files
    /// last before `README.md`.
    pub files: IndexMap<String, String>,
}

impl ModuleFiles {
    /// Iterate over the files in stable order (path, contents).
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.files
            .iter()
            .map(|(path, contents)| (path.as_str(), contents.as_str()))
    }

    /// Discover module inputs across framework and per-resource files.
    pub fn variable_names(&self) -> Result<Vec<String>> {
        let mut names = HashSet::new();
        for (path, contents) in self.iter().filter(|(path, _)| path.ends_with(".tf")) {
            let body =
                hcl::parse(contents)
                    .into_alien_error()
                    .context(ErrorData::GenericError {
                        message: format!("Failed to inspect Terraform inputs in '{path}'"),
                    })?;
            for block in body
                .blocks()
                .filter(|block| block.identifier.as_str() == "variable")
            {
                if block.labels.len() != 1 {
                    return Err(AlienError::new(ErrorData::GenericError {
                        message: format!("Invalid Terraform variable declaration in '{path}'"),
                    }));
                }
                names.insert(block.labels[0].as_str().to_string());
            }
        }
        let mut names: Vec<_> = names.into_iter().collect();
        names.sort();
        Ok(names)
    }

    /// Look up a file by relative path (e.g. `"main.tf"` / `"data.tf"`).
    pub fn get(&self, path: &str) -> Option<&str> {
        self.files.get(path).map(String::as_str)
    }
}

/// Options for Terraform module generation.
pub struct TerraformOptions<'a> {
    /// Per-`(ResourceType, Platform)` emitter dispatch. Most callers pass
    /// [`TfRegistry::built_in()`]; plugin-aware callers extend it before
    /// passing.
    pub registry: &'a TfRegistry,
    /// Human-friendly application name shown in generated review surfaces.
    pub display_name: Option<String>,
    pub stack_settings: StackSettings,
    /// Optional self-registration settings. When present, the generated module
    /// requires the configured provider and creates its registration resource
    /// after raw infrastructure is resolved. Protected modules take none: they
    /// carry no provider of the service that hosts them.
    pub registration: Option<TerraformRegistration>,
    /// The setup a module registered outside Terraform reports in its outputs
    /// (`register --import terraform` reads them). Required on protected
    /// modules; set this or `registration`, not both.
    pub setup_identity: Option<TerraformSetupIdentity>,
    /// Optional Helm chart install settings. Only Kubernetes targets with
    /// self-registration can install the chart because the chart needs the
    /// manager deployment id and deployment token.
    pub helm_install: Option<TerraformHelmInstall>,
    /// AWS regions supported by the environment that produced this
    /// module. Empty means no generated region validation.
    pub supported_aws_regions: Vec<String>,
    /// What a protected module pins from the CLI build: the machine-image publisher and the
    /// verifier image. Unprotected modules ignore it.
    pub pins: alien_core::SetupPins,
}

/// Terraform provider dependency used by self-registering modules.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerraformRegistration {
    /// Local Terraform provider name, used in `required_providers`.
    pub provider_name: String,
    pub provider_source: String,
    pub provider_version: String,
    /// Resource suffix exposed by the provider. Combined with
    /// `provider_name` to form the full Terraform type, e.g.
    /// `<provider_name>_<resource_type>`.
    pub resource_type: String,
    pub release_id: Option<String>,
    pub setup_target: String,
    pub setup_fingerprint: String,
    pub setup_fingerprint_version: u32,
    /// Emit a `<provider_name>_destroy_guard` resource. Set it only when the
    /// pinned provider version has that resource; older callers omit it.
    #[serde(default)]
    pub destroy_guard: bool,
}

impl TerraformRegistration {
    fn provider_resource_type(&self) -> String {
        format!("{}_{}", self.provider_name, self.resource_type)
    }

    fn setup_identity(&self) -> TerraformSetupIdentity {
        TerraformSetupIdentity {
            setup_target: self.setup_target.clone(),
            setup_fingerprint: self.setup_fingerprint.clone(),
            setup_fingerprint_version: self.setup_fingerprint_version,
        }
    }
}

/// Which setup a module is, as its import request names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerraformSetupIdentity {
    /// `aws`, `gcp` or `azure`.
    pub setup_target: String,
    pub setup_fingerprint: String,
    pub setup_fingerprint_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerraformHelmInstall {
    pub chart_ref: String,
    pub release_name: String,
}

/// Per-network-resource extra variables (e.g. existing VPC ids for AWS).
/// Computed once and threaded into `variables.tf`.
struct NetworkVariables {
    /// `(name, description, default)` entries for `variables.tf`.
    extra_string_vars: Vec<(String, String, Option<Expression>)>,
    /// `(name, description, default)` for list-of-string variables.
    extra_list_vars: Vec<(String, String, Option<Vec<String>>)>,
}

fn network_extra_variables(stack: &Stack, labels: &IndexMap<String, String>) -> NetworkVariables {
    let mut extra_string_vars = Vec::new();
    let mut extra_list_vars = Vec::new();
    for (resource_id, entry) in stack.resources() {
        let Some(network) = entry.config.downcast_ref::<Network>() else {
            continue;
        };
        let Some(label) = labels.get(resource_id) else {
            continue;
        };
        if let NetworkSettings::ByoVpcAws {
            vpc_id,
            public_subnet_ids,
            private_subnet_ids,
            security_group_ids,
        } = &network.settings
        {
            extra_string_vars.push((
                format!("{label}_vpc_id"),
                format!(
                    "Existing VPC ID for {} supplied by the customer.",
                    entry.display_name_or_id()
                ),
                Some(Expression::String(vpc_id.clone())),
            ));
            extra_list_vars.push((
                format!("{label}_public_subnet_ids"),
                "Existing public subnet IDs supplied by the customer.".to_string(),
                Some(public_subnet_ids.clone()),
            ));
            extra_list_vars.push((
                format!("{label}_private_subnet_ids"),
                "Existing private subnet IDs supplied by the customer.".to_string(),
                Some(private_subnet_ids.clone()),
            ));
            extra_list_vars.push((
                format!("{label}_security_group_ids"),
                "Existing security group IDs supplied by the customer.".to_string(),
                Some(security_group_ids.clone()),
            ));
        }
    }
    NetworkVariables {
        extra_string_vars,
        extra_list_vars,
    }
}

/// Generate a Terraform module for `stack` targeting `target`.
pub fn generate_terraform_module(
    stack: &Stack,
    target: TerraformTarget,
    options: TerraformOptions<'_>,
) -> Result<ModuleFiles> {
    generate_terraform_module_internal(
        stack,
        target,
        options,
        false,
        false,
        alien_core::SetupConfigurationProfile::Advanced,
    )
}

/// Generate a product module that can enable the embedded Remote Operator.
pub fn generate_product_terraform_module(
    stack: &Stack,
    target: TerraformTarget,
    options: TerraformOptions<'_>,
    requires_remote_operator_collector_token: bool,
) -> Result<ModuleFiles> {
    generate_terraform_module_internal(
        stack,
        target,
        options,
        true,
        requires_remote_operator_collector_token,
        alien_core::SetupConfigurationProfile::Advanced,
    )
}

/// Generate a product module with a distinct public configuration interface.
pub fn generate_product_terraform_module_with_profile(
    stack: &Stack,
    target: TerraformTarget,
    options: TerraformOptions<'_>,
    requires_remote_operator_collector_token: bool,
    profile: alien_core::SetupConfigurationProfile,
) -> Result<ModuleFiles> {
    generate_terraform_module_internal(
        stack,
        target,
        options,
        true,
        requires_remote_operator_collector_token,
        profile,
    )
}

fn generate_terraform_module_internal(
    stack: &Stack,
    target: TerraformTarget,
    options: TerraformOptions<'_>,
    product_remote_operator: bool,
    requires_remote_operator_collector_token: bool,
    profile: alien_core::SetupConfigurationProfile,
) -> Result<ModuleFiles> {
    let module = render_terraform_module(
        stack,
        target,
        options,
        product_remote_operator,
        requires_remote_operator_collector_token,
        profile,
    )?;
    if target.cloud_platform() == alien_core::Platform::Aws {
        crate::iam_limits::validate_role_policy_limits(&module)?;
    }
    Ok(module)
}

/// The setup the module reports in its outputs. A protected module never runs the provider of
/// the service that hosts it (that code would run with the customer's credentials during
/// `terraform apply`), so it reports through its outputs and must say which setup it is.
fn module_setup_identity(options: &TerraformOptions<'_>) -> Result<Option<TerraformSetupIdentity>> {
    let refuse = |reason: &str| {
        Err(AlienError::new(ErrorData::OperationNotSupported {
            operation: "render the Terraform module".to_string(),
            reason: reason.to_string(),
        }))
    };
    match (&options.registration, &options.setup_identity) {
        (Some(_), Some(_)) => refuse(
            "a module that registers through its provider reports that registration's setup; pass a setup identity only without registration",
        ),
        (Some(_), None) if options.stack_settings.signing.is_some() => refuse(
            "a protected module registers through `register --import terraform`, not a provider of the service that hosts it",
        ),
        (None, None) if options.stack_settings.signing.is_some() => refuse(
            "a protected module needs its setup target and fingerprint for `register --import terraform`",
        ),
        (Some(registration), None) => Ok(Some(registration.setup_identity())),
        (None, identity) => Ok(identity.clone()),
    }
}

/// Render the module without checking it against IAM quotas.
pub(crate) fn render_terraform_module(
    stack: &Stack,
    target: TerraformTarget,
    mut options: TerraformOptions<'_>,
    product_remote_operator: bool,
    requires_remote_operator_collector_token: bool,
    profile: alien_core::SetupConfigurationProfile,
) -> Result<ModuleFiles> {
    // Advanced settings replace the deployment settings whole at apply time; a protected
    // module fixes what it runs with in the module itself.
    let profile = if options.stack_settings.signing.is_some() {
        alien_core::SetupConfigurationProfile::Standard
    } else {
        profile
    };
    let setup_identity = module_setup_identity(&options)?;
    if target == TerraformTarget::Eks
        && matches!(
            options
                .stack_settings
                .kubernetes
                .as_ref()
                .and_then(|settings| settings.exposure.as_ref()),
            Some(KubernetesExposureSettings::CustomBaseDomain { .. })
        )
    {
        return Err(AlienError::new(ErrorData::OperationNotSupported {
            operation: "customBaseDomain routing in EKS Terraform setup".to_string(),
            reason: "Use custom endpoint routing, or install the Helm chart on an existing cluster for base-domain routing.".to_string(),
        }));
    }
    let mut platform_stack = stack.clone();
    alien_core::remove_off_platform_gated_resources(
        &mut platform_stack,
        target.deployment_platform(),
        options.stack_settings.compute.as_mut(),
    );
    let stack = &platform_stack;
    let labels = resource_labels(stack)?;
    let platform = target.cloud_platform();
    let mut stack_settings = options.stack_settings.clone();
    if !target.is_kubernetes() {
        alien_core::validate_automatic_setup_resources(
            stack,
            platform,
            stack_settings.setup_management,
        )?;
        if platform == alien_core::Platform::Aws {
            alien_core::sandbox_egress::require_internet_sandbox_gateway(stack)?;
        }
    }
    if target.is_kubernetes() {
        // Logical compute pools use the cluster's existing nodes. Cloud fleet
        // selections must not become Kubernetes setup inputs or import data.
        if let Some(compute) = stack_settings.compute.as_mut() {
            compute.pools.clear();
            if compute.containers.is_empty() {
                stack_settings.compute = None;
            }
        }
    }
    if stack_settings.network.is_none() {
        stack_settings.network = Network::preflight_settings(stack);
    }
    if target.is_kubernetes()
        && matches!(
            target.cloud_platform(),
            alien_core::Platform::Aws | alien_core::Platform::Gcp
        )
        && stack_settings.network.is_none()
    {
        stack_settings.network = Some(NetworkSettings::Create {
            cidr: None,
            availability_zones: 2,
        });
    }
    // The condition under which a Kubernetes module keeps a network (see `effective_gate`):
    // `None` when the stack has none, `Some(None)` when it keeps one in every mode.
    let kubernetes_network_gate: Option<Option<String>> = if target.is_kubernetes() {
        stack.resources().find_map(|(id, entry)| {
            (entry.config.resource_type() == Network::RESOURCE_TYPE)
                .then(|| effective_gate(stack, id, entry, target))
        })
    } else {
        None
    };
    // An AKS module has no `network_mode` variable: the network setting it registers is a fixed
    // default. For an existing cluster the manager prepares the stack with no network unless the
    // stack needs one, so that default is registered only while the module expects the network.
    let mut conditional_network_setting: Option<(String, String)> = None;
    if target == TerraformTarget::Aks {
        if let (Some(settings), Some(Some(gate))) = (
            stack_settings.network.clone(),
            kubernetes_network_gate.clone(),
        ) {
            let json = serde_json::to_string(&settings)
                .into_alien_error()
                .map_err(|err| {
                    AlienError::new(ErrorData::JsonSerializationFailed {
                        reason: format!("failed to serialize the network setting: {err}"),
                    })
                })?;
            conditional_network_setting = Some((gate, json));
            stack_settings.network = None;
        }
    }
    let stack_inputs = stack_inputs_for_terraform(stack, target);
    validate_stack_inputs_for_terraform(&stack_inputs)?;

    let mut per_resource: IndexMap<String, TfFragment> = IndexMap::new();
    // Each entry carries the gate it is conditional on, so `locals_body` can
    // drop declined resources from the registration list.
    let mut registration_resources: Vec<(Option<String>, Expression)> = Vec::new();
    let mut shared_locals: IndexMap<String, Expression> = IndexMap::new();
    let mut gated = crate::gating::GatedAddresses::default();
    let mut deployer_secrets_vault_binding: Option<Expression> = None;
    // Vaults this module sets up on a Kubernetes target, for the erase helper. A vault the
    // installer binds to infrastructure of their own never reaches the emit loop.
    let mut module_vault_ids: Vec<(String, String)> = Vec::new();
    // The chart's `infrastructure` entries for resources this module creates.
    let mut chart_infrastructure: Vec<(Option<String>, String, Expression)> = Vec::new();
    // Resources this module doesn't create: the installer supplies their bindings.
    let mut installer_bindings: Vec<(String, String)> = Vec::new();

    // Whether setup creates this resource: it is emitted, and an emitter is registered for it (a
    // type the installer binds to infrastructure it already has is the deployer's).
    let creates_resource = |entry: &alien_core::ResourceEntry| {
        alien_core::emits_package_scaffolding(
            entry,
            stack_settings.setup_management,
            alien_core::SetupTarget::from_cloud(platform, target.is_kubernetes()),
        ) && options
            .registry
            .emitter(&entry.config.resource_type(), platform)
            .is_some()
    };
    if target.is_kubernetes() {
        alien_core::refuse_unreachable_databases(
            stack,
            &stack_settings,
            platform,
            Some("set the stack's network to the cluster's own network"),
            &creates_resource,
        )?;
    }

    for (resource_id, resource) in stack.resources() {
        let resource_type = resource.config.resource_type();
        if !alien_core::emits_package_scaffolding(
            resource,
            stack_settings.setup_management,
            alien_core::SetupTarget::from_cloud(platform, target.is_kubernetes()),
        ) {
            // The runtime creates this resource after setup, when no one may widen a
            // workload's role, so setup still writes the grants profiles hold on it.
            let ctx = EmitContext {
                stack,
                resource,
                resource_id,
                platform,
                targets_kubernetes: target.is_kubernetes(),
                stack_settings: &stack_settings,
                names: &labels,
                pins: &options.pins,
            };
            let mut fragment = TfFragment::default();
            emit_custom_resource_grants(&ctx, &mut fragment)?;
            if !fragment.resource_blocks.is_empty() {
                if let Some(input_id) = resource.enabled_when.as_deref() {
                    check_gate_input(&stack_inputs, resource_id, input_id)?;
                    crate::gating::gate_fragment(&mut fragment, resource_id, input_id, &mut gated)?;
                }
                per_resource.insert(resource_id.clone(), fragment);
            }
            continue;
        }

        stack.check_setup_format(
            resource_id,
            &resource_type,
            SetupFormat::Terraform,
            platform,
        )?;
        // A type with no emitter on this target that the installer can bind to existing
        // infrastructure is left out of the module; the installer supplies its binding. An
        // emitter registered for the type (an embedder may add one) always wins.
        if target.is_kubernetes()
            && options.registry.emitter(&resource_type, platform).is_none()
            && alien_core::EXTERNAL_BINDING_TYPES.contains(&resource_type.as_ref())
        {
            installer_bindings.push((resource_id.clone(), resource_type.as_ref().to_string()));
            continue;
        }

        let emitter = options.registry.require(&resource_type, platform)?;
        let ctx = EmitContext {
            stack,
            resource,
            resource_id,
            platform,
            targets_kubernetes: target.is_kubernetes(),
            stack_settings: &stack_settings,
            names: &labels,
            pins: &options.pins,
        };

        if let Some(input_id) = resource.enabled_when.as_deref() {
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
            check_gate_input(&stack_inputs, resource_id, input_id)?;
        }

        let mut fragment = emitter.emit_with_registry(&ctx, options.registry)?;
        emit_custom_resource_grants(&ctx, &mut fragment)?;
        // What decides whether the resource exists: the deployer's input, or, for the network of
        // a Kubernetes module, whether the module creates the cluster.
        let gate = effective_gate(stack, resource_id, resource, target);
        if let Some(input_id) = gate.as_deref() {
            crate::gating::gate_fragment(&mut fragment, resource_id, input_id, &mut gated)?;
        }
        // Grants this fragment renders on behalf of OTHER resources' gates.
        // Applied here, in the emit loop, because the GCP dedup pass below
        // folds sibling counts together and has to see them already installed.
        crate::gating::apply_gated_contributions(&mut fragment, &mut gated)?;
        // Split per-emitter `locals` out of the per-resource file \u2014 they
        // belong in `locals.tf` so reviewers see all locals together.
        let local_contributions = std::mem::take(&mut fragment.locals);
        shared_locals.extend(local_contributions);
        per_resource.insert(resource_id.clone(), fragment);
        if target.is_kubernetes()
            && resource_type.as_ref() == alien_core::Vault::RESOURCE_TYPE.as_ref()
        {
            module_vault_ids.push((
                resource_id.to_string(),
                labels.get(resource_id).cloned().unwrap_or_default(),
            ));
        }

        if resource_id.as_str() == alien_core::DEPLOYER_SECRETS_VAULT_ID {
            deployer_secrets_vault_binding = emitter.emit_binding_ref(&ctx)?;
        } else if target.is_kubernetes()
            && CHART_BOUND_TYPES.contains(&resource.config.resource_type().as_ref())
        {
            // The chart takes the resources a Kubernetes install doesn't create
            // as `infrastructure` bindings. Their payload names the service;
            // the chart also wants the resource type.
            if let Some(Expression::Object(mut binding)) = emitter.emit_binding_ref(&ctx)? {
                binding.insert(
                    hcl::expr::ObjectKey::Identifier(Identifier::sanitized("type")),
                    // The binding's type is the snake_case form of the resource type
                    // (`artifact-registry` is `artifact_registry`).
                    Expression::String(resource.config.resource_type().as_ref().replace('-', "_")),
                );
                chart_infrastructure.push((
                    gate.clone(),
                    resource_id.clone(),
                    Expression::Object(binding),
                ));
            }
        }

        let registration_data = emitter.emit_import_ref(&ctx)?;
        registration_resources.push((
            gate,
            expr::object([
                ("id", Expression::String(resource_id.to_string())),
                ("type", Expression::String(resource_type.to_string())),
                ("importData", registration_data),
            ]),
        ));
    }

    if target.is_kubernetes() {
        crate::k8s_identity::overlay_per_resource(
            stack,
            target,
            &labels,
            &mut per_resource,
            &mut shared_locals,
        )?;
    }
    let has_chart_service_accounts = shared_locals.contains_key("helm_service_accounts");
    if matches!(platform, alien_core::Platform::Gcp) {
        dedupe_gcp_support_resources(&mut per_resource)?;
    }
    if matches!(platform, alien_core::Platform::Azure) {
        dedupe_azure_role_assignments(&mut per_resource)?;
    }
    apply_resource_dependencies(stack, &mut per_resource);
    if platform == alien_core::Platform::Aws {
        // The verifier's role keeps its one inline policy: setup's limits name it, and its
        // grants are the verifier's alone.
        let verifier = stack
            .resources()
            .find(|(_, entry)| {
                entry.config.resource_type() == alien_core::SigningVerifier::RESOURCE_TYPE
            })
            .and_then(|(id, _)| per_resource.shift_remove_full(id.as_str()));
        crate::aws_role_policies::consolidate_role_policies(
            &mut per_resource,
            &shared_locals,
            &mut gated,
        )?;
        if let Some((index, id, fragment)) = verifier {
            per_resource.shift_insert(index, id, fragment);
        }
    }
    // EKS uses IAM roles for the cluster and IRSA, not Lambda execution.
    // Making its subnets depend on those roles creates a Terraform cycle.
    if target == TerraformTarget::Aws {
        apply_aws_network_iam_dependency(stack, &shared_locals, &mut per_resource);
    }
    if matches!(platform, alien_core::Platform::Azure) {
        emit_azure_setup_resource_role_definitions(&mut per_resource, stack, &stack_settings)?;
        apply_azure_resource_group_dependency(stack, &labels, &mut per_resource);
    }
    // Every fragment is emitted and every generator-injected block exists by
    // now, so references to gated addresses — wherever they live — can be
    // rewritten to index into the gate's count. `depends_on` is exempt inside
    // the rewrite; the registration's own depends_on uses whole-resource
    // references that stay valid on counted resources.
    if !gated.is_empty() {
        for fragment in per_resource.values_mut() {
            crate::gating::rewrite_fragment_references(fragment, &gated);
        }
        for (_name, expression) in shared_locals.iter_mut() {
            crate::gating::rewrite_expression(expression, &gated);
        }
        for (_gate, expression) in registration_resources.iter_mut() {
            crate::gating::rewrite_expression(expression, &gated);
        }
        for (_gate, _id, expression) in chart_infrastructure.iter_mut() {
            crate::gating::rewrite_expression(expression, &gated);
        }
    }

    let chart_infrastructure_value = chart_infrastructure_value(chart_infrastructure);

    let gcp_iam_propagation_dependencies = if matches!(platform, alien_core::Platform::Gcp) {
        gcp_iam_resource_addresses(&per_resource)
    } else {
        Vec::new()
    };
    let gcp_iam_propagation_barrier = if gcp_iam_propagation_dependencies.is_empty() {
        None
    } else {
        Some(expr::traversal(["time_sleep", "gcp_iam_propagation"]))
    };
    let mut import_depends_on: Vec<Expression> = per_resource
        .values()
        .flat_map(|fragment| fragment.resource_blocks.iter())
        .filter_map(resource_address)
        .collect();
    if let Some(barrier) = &gcp_iam_propagation_barrier {
        import_depends_on.push(barrier.clone());
    }
    let management_label = stack
        .resources()
        .find(|(_, entry)| entry.config.resource_type() == RemoteStackManagement::RESOURCE_TYPE)
        .map(|(id, _)| resource_label_for_file(&labels, id).to_string());
    let mut signing = signing_blocks(
        &stack_settings,
        target,
        management_label.as_deref(),
        &stack.application_vault_ids(),
    )?;
    // The signing parameters and the verifier need their APIs (Parameter Manager, Cloud Run)
    // enabled first.
    let service_activations: Vec<Expression> = per_resource
        .values()
        .flat_map(|fragment| fragment.resource_blocks.iter())
        .filter(|block| {
            block.labels.first().map(|kind| kind.as_str()) == Some("google_project_service")
        })
        .filter_map(resource_address)
        .collect();
    if !service_activations.is_empty() {
        let verifier = per_resource
            .iter_mut()
            .filter(|(id, _)| {
                stack.resources.get(id.as_str()).is_some_and(|entry| {
                    entry.config.resource_type() == alien_core::SigningVerifier::RESOURCE_TYPE
                })
            })
            .flat_map(|(_, fragment)| fragment.resource_blocks.iter_mut());
        for block in signing
            .iter_mut()
            .chain(verifier)
            .filter(|block| resource_address(block).is_some())
        {
            upsert_depends_on(block, &service_activations);
        }
    }
    import_depends_on.extend(signing.iter().filter_map(resource_address));

    let network_vars = network_extra_variables(stack, &labels);
    let include_kubernetes_provider = target.is_kubernetes()
        && (has_resource_type(&per_resource, "kubernetes_manifest") || product_remote_operator);
    let include_helm_provider = target.is_kubernetes()
        && installs_helm_chart(
            options.registration.is_some(),
            options.helm_install.is_some(),
        );
    // All three azapi resource kinds: the sandbox group is a plain `azapi_resource`, and a
    // missing provider block fails at `terraform init` rather than at plan, which reads as a
    // broken package rather than a missing declaration.
    let emits_azapi_resource = has_resource_type(&per_resource, "azapi_resource");
    let emits_azure_kv_tables = platform == alien_core::Platform::Azure
        && stack.resources().any(|(id, entry)| {
            entry.config.resource_type() == Kv::RESOURCE_TYPE && per_resource.contains_key(id)
        });
    let include_azapi_provider = has_resource_type(&per_resource, "azapi_update_resource")
        || has_resource_type(&per_resource, "azapi_resource_action")
        || emits_azapi_resource;
    // Cloud Control, for AWS APIs the main provider has not caught up with. Keyed off what was
    // actually emitted, so a stack without one of those resources is unchanged.
    // Keyed off the connector, not the image: the image is a Cloud Control resource from the
    // `aws` provider, and only the connector still goes through `awscc`.
    let include_awscc_provider = has_resource_type(
        &per_resource,
        crate::emitters::aws::sandbox::NETWORK_CONNECTOR_RESOURCE,
    );
    // The reasoning engine is a google-beta-only type. Keyed off the emitted block so a stack
    // without a Frozen sandbox declares nothing extra.
    // Service agents (`google_project_service_identity`) are google-beta-only too: a data store
    // with a customer key needs its agent to exist before the key can name it.
    let include_google_beta_provider =
        has_resource_type(
            &per_resource,
            crate::emitters::gcp::agent_platform_engine::ENGINE_RESOURCE,
        ) || has_resource_type(&per_resource, "google_project_service_identity");
    // Any barrier at all needs the provider declared, not only GCP's: the AWS sandbox emits one
    // of its own, and a missing declaration fails at init rather than at plan.
    let include_time_provider = gcp_iam_propagation_barrier.is_some()
        || has_resource_type(
            &per_resource,
            crate::emitters::aws::sandbox::PROPAGATION_BARRIER_RESOURCE,
        );
    // The Azure egress gateway VMs take an SSH key (no password login), generated by `tls`.
    let include_tls_provider = has_resource_type(&per_resource, "tls_private_key");
    let setup_only = is_setup_only(stack, &stack_settings);
    let has_remote_management =
        stack_has_resource_type(stack, RemoteStackManagement::RESOURCE_TYPE);
    let has_remote_bindings = stack_has_resource_type(stack, RemoteBindings::RESOURCE_TYPE);
    let needs_azure_management_inputs =
        matches!(target.cloud_platform(), alien_core::Platform::Azure)
            && (has_remote_management || has_remote_bindings);
    let deployment_name_default =
        default_deployment_name(options.display_name.as_deref(), stack.id());

    let setup_import_format_version = per_resource.values().fold(
        setup_import_format_version_for_platform(target.cloud_platform()),
        |version, fragment| version.max(fragment.minimum_setup_import_format_version),
    );
    let has_ephemeral = per_resource
        .values()
        .any(|fragment| !fragment.ephemeral_blocks.is_empty());
    let mut files: IndexMap<String, String> = IndexMap::new();
    files.insert(
        "versions.tf".to_string(),
        render_body(versions_body(
            target,
            options.registration.as_ref(),
            include_time_provider,
            include_kubernetes_provider,
            include_helm_provider,
            include_azapi_provider,
            include_awscc_provider,
            include_google_beta_provider,
            include_tls_provider,
            has_ephemeral,
            per_resource.values().any(|fragment| {
                fragment
                    .moved_blocks
                    .iter()
                    .any(|block| block.identifier.as_str() == "removed")
            }),
            target == TerraformTarget::Azure
                && stack.resources().any(|(_, entry)| {
                    entry
                        .config
                        .downcast_ref::<alien_core::Storage>()
                        .is_some_and(|storage| !storage.lifecycle_rules.is_empty())
                }),
            stack_inputs.iter().any(|input| input.when.is_some()),
        ))?,
    );
    files.insert(
        "variables.tf".to_string(),
        render_body(variables_body(
            target,
            &network_vars,
            &stack_settings,
            options.registration.as_ref(),
            options.helm_install.as_ref(),
            product_remote_operator,
            &deployment_name_default,
            needs_azure_management_inputs,
            target.cloud_platform() == alien_core::Platform::Gcp
                && (has_remote_management || has_remote_bindings),
            setup_only,
            &options.supported_aws_regions,
            &stack_inputs,
            network_mode_names_subnets(stack, target),
            !target.is_kubernetes() && alien_core::sandbox_egress::has_sandbox_gateway(stack),
            crate::emitters::aws::network::selects_zones_for_machines(
                stack,
                target.is_kubernetes(),
            ),
            profile,
        )?)?,
    );
    files.insert(
        "providers.tf".to_string(),
        render_body(providers_body(
            target,
            options.registration.as_ref(),
            include_kubernetes_provider,
            include_helm_provider,
            include_azapi_provider,
            include_awscc_provider,
            include_google_beta_provider,
        ))?,
    );
    files.insert(
        "resource_prefix.tf".to_string(),
        render_body(resource_prefix_body())?,
    );
    files.insert(
        "locals.tf".to_string(),
        render_body(locals_body(
            target,
            &stack_settings,
            registration_resources,
            &shared_locals,
            has_remote_management,
            setup_only,
            profile,
            conditional_network_setting.as_ref(),
            kubernetes_network_gate.as_ref().map(|gate| gate.as_deref()),
            target == TerraformTarget::Gke
                && crate::emitters::gcp::network::uses_cluster_network(stack, &labels),
        )?)?,
    );

    // Keep the manifest tied to actual emitted blocks, including extension emitters.
    // Access policies remain in state so teardown can revoke them independently.
    let retained_data_addresses: Vec<String> = per_resource
        .values()
        .flat_map(|fragment| {
            fragment
                .resource_blocks
                .iter()
                .map(move |block| (fragment, block))
        })
        .filter(|(_, block)| block.identifier.as_str() == "resource")
        .filter_map(|(fragment, block)| {
            let kind = block.labels.first()?.as_str();
            let label = block.labels.get(1)?.as_str();
            (fragment.is_retained(block)
                || matches!(
                    kind,
                    "aws_s3_bucket"
                        | "aws_s3_bucket_server_side_encryption_configuration"
                        | "aws_s3_bucket_ownership_controls"
                        | "aws_s3_bucket_public_access_block"
                        | "aws_s3_bucket_versioning"
                        | "aws_dynamodb_table"
                        | "aws_ecr_repository"
                        | "aws_kms_key"
                ))
            .then(|| format!("{kind}.{label}"))
        })
        .collect();
    // Every supported cloud package carries the same fail-closed uninstall entry point,
    // including key-only and access-only packages with an empty data inventory.
    let has_retention_workflow = matches!(
        target,
        TerraformTarget::Aws
            | TerraformTarget::Eks
            | TerraformTarget::Gcp
            | TerraformTarget::Gke
            | TerraformTarget::Azure
            | TerraformTarget::Aks
    );
    if has_retention_workflow {
        files.insert(
            "retained-data.json".into(),
            serde_json::to_string_pretty(&retained_data_addresses)
                .into_alien_error()
                .context(ErrorData::GenericError {
                    message: "Could not serialize retained resource addresses".into(),
                })?,
        );
        files.insert(
            "retain-data.py".into(),
            retain_data_helper(
                &retained_data_addresses,
                &setup_notification_markers(stack, &labels),
            )?,
        );
    }

    let has_erase_vault_helper = target.is_kubernetes() && !module_vault_ids.is_empty();
    if has_erase_vault_helper {
        files.insert(
            "erase-vault-data.json".into(),
            erase_vault_data_config(target, &module_vault_ids)?,
        );
        files.insert(
            "erase-vault-data.py".into(),
            include_str!("templates/erase-vault-data.py").to_string(),
        );
    }

    if emits_azure_kv_tables {
        files.insert("import-kv-tables.py".into(), import_kv_tables_helper()?);
    }

    let resource_inventory = resource_inventory(stack, &per_resource);
    for (resource_id, fragment) in per_resource {
        let body = fragment_to_body(fragment);
        if !body_is_empty(&body) {
            let file_name = format!("{}.tf", resource_label_for_file(&labels, &resource_id));
            files.insert(file_name, render_body(body)?);
        }
    }
    if !signing.is_empty() {
        files.insert(
            "signing.tf".to_string(),
            render_body(Body::from(
                signing
                    .into_iter()
                    .map(Structure::Block)
                    .collect::<Vec<_>>(),
            ))?,
        );
    }
    if !gcp_iam_propagation_dependencies.is_empty() {
        files.insert(
            "iam_propagation.tf".to_string(),
            render_body(gcp_iam_propagation_body(&gcp_iam_propagation_dependencies))?,
        );
    }
    files.insert(
        "registration.tf".to_string(),
        render_body(registration_body(
            target,
            setup_import_format_version,
            stack_settings.setup_management,
            options.registration.as_ref(),
            setup_identity.as_ref(),
            stack_settings.signing.is_some(),
            &import_depends_on,
            terraform_input_values_expression(&stack_inputs),
        )?)?,
    );
    if let Some(registration) = options.registration.as_ref().filter(|registration| {
        verified_setup::supported(target, stack_settings.setup_management, Some(registration))
    }) {
        files.insert(
            "setup_record.tf".to_string(),
            verified_setup::record_file(target, registration, setup_import_format_version)?,
        );
    }
    if options
        .helm_install
        .as_ref()
        .filter(|_| target.is_kubernetes() && options.registration.is_some())
        .is_some()
    {
        files.insert(
            "helm.tf".to_string(),
            render_body(helm_install_body(
                options.registration.as_ref().expect("checked above"),
                product_remote_operator,
                requires_remote_operator_collector_token,
                &[],
                chart_infrastructure_value.as_ref(),
            ))?,
        );
    }
    files.insert(
        "outputs.tf".to_string(),
        render_body(outputs_body(
            target,
            setup_import_format_version,
            options.registration.as_ref(),
            setup_identity.as_ref(),
            protected_outputs(target, &stack_settings, management_label.as_deref()),
            &stack_inputs,
            deployer_secret_outputs(stack, target, deployer_secrets_vault_binding.as_ref())?
                .into_iter()
                .chain(chart_infrastructure_output(
                    chart_infrastructure_value.clone(),
                ))
                .chain(installer_bindings_output(&installer_bindings))
                .chain(chart_service_accounts_output(has_chart_service_accounts))
                .collect(),
        ))?,
    );
    if let Some(contents) = remote_bindings_permissions_md(stack, target) {
        files.insert("PERMISSIONS.md".to_string(), contents);
    }
    files.insert(
        "README.md".to_string(),
        readme_md(
            stack,
            &resource_inventory,
            target,
            options.registration.as_ref(),
            options.display_name.as_deref(),
            &stack_settings,
            options.helm_install.as_ref(),
            product_remote_operator,
            requires_remote_operator_collector_token,
            &stack_inputs,
            emits_azapi_resource,
            emits_azure_kv_tables,
            profile,
            has_erase_vault_helper,
        ),
    );

    if let Some(note) = installer_bindings_readme(&installer_bindings) {
        if let Some(readme) = files.get_mut("README.md") {
            readme.push_str(&note);
        }
    }

    if matches!(target, TerraformTarget::Azure | TerraformTarget::Aks)
        && stack.resources.values().any(|entry| {
            entry
                .config
                .downcast_ref::<alien_core::AzureStorageAccount>()
                .is_some()
        })
    {
        if let Some(readme) = files.get_mut("README.md") {
            readme.push_str(include_str!("templates/azure-shared-storage.md"));
        }
    }

    if has_ephemeral {
        if let Some(readme) = files.get_mut("README.md") {
            readme.push_str(include_str!("templates/database-credentials.md"));
        }
    }

    if has_retention_workflow {
        if let Some(readme) = files.get_mut("README.md") {
            readme.push_str(
                if matches!(target, TerraformTarget::Gcp | TerraformTarget::Gke) {
                    include_str!("templates/retained-data-gcp.md")
                } else if matches!(target, TerraformTarget::Azure | TerraformTarget::Aks) {
                    include_str!("templates/retained-data-azure.md")
                } else {
                    include_str!("templates/retained-data.md")
                },
            );
        }
        if retained_data_addresses
            .iter()
            .any(|address| address.starts_with("aws_s3_bucket_notification."))
        {
            if let Some(readme) = files.get_mut("README.md") {
                readme.push_str(include_str!("templates/retained-data-s3-notifications.md"));
            }
        }
    }

    if has_erase_vault_helper {
        if let Some(readme) = files.get_mut("README.md") {
            readme.push_str(&erase_vault_data_readme(target));
        }
    }

    if let (Some(section), Some(readme)) = (extensions_md(stack), files.get_mut("README.md")) {
        readme.push_str(&section);
    }

    // Last net: a reference hidden in a raw string escapes the AST rewrite;
    // catch it in the rendered output instead of shipping it.
    crate::gating::scan_rendered_for_unindexed(&files, &gated)?;

    if let Some(guard) =
        existing_cluster_network_guard(stack, &stack_settings, target, &creates_resource)
    {
        files.insert(
            "existing-cluster-network-guard.tf".into(),
            render_body(guard)?,
        );
    }
    // Inventory entries are literal addresses, never Terraform references. Add
    // this metadata after the reference audit so a counted address is not
    // mistaken for an unindexed traversal or rewritten into an instance.
    if has_retention_workflow {
        // Persist the installed inventory in the backend before package files can
        // be overwritten. Removal checks compare against state, not the new plan.
        files.insert(
            "retention-inventory.tf".into(),
            render_body(Body::from(vec![nested(resource_block(
                "terraform_data",
                "retention_inventory",
                [attr(
                    "input",
                    expr::object([
                        ("version", Expression::from(1)),
                        (
                            "addresses",
                            Expression::Array(
                                retained_data_addresses
                                    .iter()
                                    .cloned()
                                    .map(Expression::String)
                                    .collect(),
                            ),
                        ),
                    ]),
                )],
            ))]))?,
        );
    }

    // The destroy guard must be destroyed before every other resource, so a
    // refused destroy has removed nothing, not even state-only markers that
    // depend on nothing. Terraform destroys a resource before what it depends
    // on; list every other managed resource. Added after the reference audit
    // above: these are whole-resource references, valid for gated resources.
    if let Some(registration) = options
        .registration
        .as_ref()
        .filter(|registration| registration.destroy_guard && files.contains_key("helm.tf"))
    {
        let guard_address = format!("{}_destroy_guard.this", registration.provider_name);
        let guard_after = managed_resource_addresses(&files, &guard_address)?;
        files.insert(
            "helm.tf".to_string(),
            render_body(helm_install_body(
                registration,
                product_remote_operator,
                requires_remote_operator_collector_token,
                &guard_after,
                chart_infrastructure_value.as_ref(),
            ))?,
        );
    }

    let mut module = ModuleFiles { files };

    // Best-effort `terraform fmt` pass so output matches what
    // `terraform fmt -check` expects. If terraform isn't installed we ship
    // the hcl-rs output as-is \u2014 it parses identically; only attribute
    // equals-sign alignment differs.
    //
    // A protected module skips it: a signed release records its digest, and
    // its bytes must not depend on what is on the renderer's PATH.
    if stack_settings.signing.is_none() {
        let _ = format_with_terraform(&mut module);
    }

    Ok(module)
}

/// The README section listing each extension the stack uses: its version, the identity its
/// controllers run as when setup creates one, and the origins outside the cloud its controllers
/// may call.
fn extensions_md(stack: &Stack) -> Option<String> {
    if stack.extensions.is_empty() {
        return None;
    }
    let lines = stack
        .extensions
        .iter()
        .map(|extension| {
            let mut line = format!("- `{}` version {}.", extension.name, extension.version);
            let identity = stack.resources().find(|(_, entry)| {
                entry
                    .config
                    .downcast_ref::<alien_core::ServiceAccount>()
                    .is_some_and(|account| account.extension.as_deref() == Some(&extension.name))
            });
            match identity {
                Some((identity_id, _)) => line.push_str(&format!(
                    " Its controllers run as `{identity_id}`, with only the permissions this module grants it."
                )),
                None => line.push_str(
                    " Setup creates no identity for it, so its controllers hold none of this deployment's cloud credentials.",
                ),
            }
            if !extension.egress.is_empty() {
                line.push_str(&format!(
                    " Its controllers may also call, with none of this deployment's credentials: {}.",
                    extension.egress.join(", ")
                ));
            }
            line
        })
        .collect::<Vec<_>>();
    Some(format!(
        "\n## Extensions\n\nThis deployment uses these extensions.\n\n{}\n",
        lines.join("\n")
    ))
}

/// Re-validated at render time like the CloudFormation generator: a caller that renders without
/// running preflights must fail here, not ship a module whose `var.input_x` is undeclared or a
/// string.
fn check_gate_input(
    stack_inputs: &[StackInputDefinition],
    resource_id: &str,
    input_id: &str,
) -> Result<()> {
    alien_core::find_boolean_gate_input(stack_inputs, input_id).map_err(|issue| {
        AlienError::new(ErrorData::OperationNotSupported {
            operation: format!("enabled('{input_id}')"),
            reason: match issue {
                alien_core::GateInputIssue::Undeclared => format!(
                    "resource '{resource_id}' is gated on stack input '{input_id}', \
                     which this module never asks the deployer for"
                ),
                alien_core::GateInputIssue::NotBoolean(kind) => format!(
                    "resource '{resource_id}' is gated on stack input '{input_id}', \
                     which is a {kind:?} input rather than a boolean"
                ),
            },
        })
    })?;
    Ok(())
}

fn remote_bindings_permissions_md(stack: &Stack, target: TerraformTarget) -> Option<String> {
    let resources = stack
        .resources()
        .filter_map(|(resource_id, entry)| {
            // The document a security team approves the grant from, so it lists only bindings the
            // module actually installs a policy for. A Kubernetes target skips sandbox emission
            // altogether, so a sandbox entry here would document a grant it never installs.
            let skipped = target.is_kubernetes()
                && entry.config.resource_type() == alien_core::Sandbox::RESOURCE_TYPE;
            (!skipped && alien_core::remote_bindings::remote_binding_is_deliverable(entry))
                .then(|| alien_core::remote_bindings::remote_binding_for_entry(entry))
                .flatten()
                .map(|definition| (resource_id, definition))
        })
        .collect::<Vec<_>>();
    if resources.is_empty() {
        return None;
    }

    let mut lines = vec![
        "# Application access permissions".to_string(),
        String::new(),
        "The setup creates one narrow application access identity. It can access only the resources listed below; it does not receive the setup's management permissions.".to_string(),
    ];
    for (resource_id, definition) in resources {
        lines.extend([
            String::new(),
            format!("## `{resource_id}` ({})", definition.resource_type),
            String::new(),
            format!("{}.", definition.description.trim_end_matches('.')),
            String::new(),
            format!(
                "Permission set: `{}` (revision {}).",
                definition.permission_set, definition.revision
            ),
        ]);
        let Some(permission_set) = alien_permissions::get_permission_set(definition.permission_set)
        else {
            continue;
        };
        match target.cloud_platform() {
            alien_core::Platform::Aws => {
                for entry in permission_set.platforms.aws.as_deref().unwrap_or_default() {
                    append_permission_entry(
                        &mut lines,
                        entry.description.as_deref(),
                        &code_spans(entry.grant.actions.as_deref()),
                        entry.binding.resource.as_ref().map(|binding| {
                            permission_doc_scope(&binding.resources.join(", "), target, resource_id)
                        }),
                    );
                }
            }
            alien_core::Platform::Gcp => {
                for entry in permission_set.platforms.gcp.as_deref().unwrap_or_default() {
                    append_permission_entry(
                        &mut lines,
                        entry.description.as_deref(),
                        &code_spans(entry.grant.permissions.as_deref()),
                        entry.binding.resource.as_ref().map(|binding| {
                            permission_doc_scope(&binding.scope, target, resource_id)
                        }),
                    );
                }
            }
            alien_core::Platform::Azure => {
                for entry in permission_set
                    .platforms
                    .azure
                    .as_deref()
                    .unwrap_or_default()
                {
                    // Roles and data actions together: an Azure grant may carry either, and a set
                    // granting only a predefined role would otherwise render as a heading with
                    // nothing under it — the strongest grant in the package documented as empty.
                    let mut granted: Vec<String> = entry
                        .grant
                        .predefined_roles
                        .iter()
                        .flatten()
                        // The annotation sits outside the code span: a reader has to be able to
                        // tell the role's real name from a note about it.
                        .map(|role| format!("`{role}` (built-in role)"))
                        .collect();
                    granted.extend(
                        entry
                            .grant
                            .data_actions
                            .iter()
                            .flatten()
                            .map(|action| format!("`{action}`")),
                    );
                    append_permission_entry(
                        &mut lines,
                        entry.description.as_deref(),
                        &granted,
                        entry.binding.resource.as_ref().map(|binding| {
                            permission_doc_scope(&binding.scope, target, resource_id)
                        }),
                    );
                }
            }
            _ => {}
        }
    }
    lines.push(String::new());
    Some(lines.join("\n"))
}

fn permission_doc_scope(scope: &str, target: TerraformTarget, resource_id: &str) -> String {
    let resource_name = match target.cloud_platform() {
        alien_core::Platform::Azure => format!(
            "${{replace(lower(\"${{local.resource_prefix}}-{resource_id}\"), \"_\", \"-\")}}"
        ),
        _ => format!("${{local.resource_prefix}}-{resource_id}"),
    };
    // Vertex AI assigns a reasoning engine's id at apply, so no scope can name it. The engine's
    // display name is what an approver can find in the module, and the path still shows the
    // boundary: this engine's sessions, not the project's.
    let scope = match scope.strip_suffix("/reasoningEngines/${resourceName}") {
        Some(parent) => format!(
            "{parent}/reasoningEngines/(the id assigned at apply to {resource_name}-engine)"
        ),
        None => scope.to_string(),
    };
    scope
        // Sandbox templates carry the prefix separately; storage templates include it in
        // resourceName. Resolve the pair first so the document matches the installed grant.
        .replace("${stackPrefix}-${resourceName}", &resource_name)
        .replace("${resourceName}", &resource_name)
        .replace("${stackPrefix}", "${local.resource_prefix}")
        .replace("${awsRegion}", "${data.aws_region.current.region}")
        .replace(
            "${awsAccountId}",
            "${data.aws_caller_identity.current.account_id}",
        )
        .replace("${projectName}", "${var.gcp_project}")
        .replace("${region}", "${var.gcp_region}")
        .replace("${subscriptionId}", "${var.azure_subscription_id}")
        .replace("${resourceGroup}", "${var.azure_resource_group_name}")
        .replace(
            "${storageAccountName}",
            "${azurerm_storage_account.default_storage_account.name}",
        )
}

/// Wraps each name in a code span, for the callers whose entries are names and nothing else.
fn code_spans(permissions: Option<&[String]>) -> Vec<String> {
    permissions
        .unwrap_or_default()
        .iter()
        .map(|permission| format!("`{permission}`"))
        .collect()
}

/// `permissions` arrives already rendered as markdown, so a caller can annotate an entry outside
/// its code span rather than inside the name.
fn append_permission_entry(
    lines: &mut Vec<String>,
    description: Option<&str>,
    permissions: &[String],
    scope: Option<String>,
) {
    if let Some(description) = description {
        lines.extend([String::new(), format!("- {description}")]);
    }
    if let Some(scope) = scope {
        lines.push(format!("  Scope: `{scope}`"));
    }
    for permission in permissions {
        lines.push(format!("  - {permission}"));
    }
}

/// Writes the grants profiles hold on a custom resource: a workload that links it gets the
/// sets its type links.
///
/// A built-in resource's emitter writes these for its own type. A custom type's emitter comes
/// from an extension, so the generator writes them. On Google Cloud the service account's own
/// emitter already binds them at the project.
fn emit_custom_resource_grants(ctx: &EmitContext<'_>, fragment: &mut TfFragment) -> Result<()> {
    if ctx
        .resource
        .config
        .downcast_ref::<alien_core::CustomResource>()
        .is_none()
    {
        return Ok(());
    }
    match ctx.platform {
        alien_core::Platform::Aws => {
            crate::emitters::aws::helpers::emit_custom_resource_grants(ctx, fragment)
        }
        alien_core::Platform::Azure => {
            let label = ctx
                .name_for(ctx.resource_id)
                .map(str::to_owned)
                .unwrap_or_else(|| ctx.resource_id.replace('-', "_"));
            let resource_type = ctx.resource.config.resource_type().to_string();
            crate::emitters::azure::helpers::emit_profile_grants(
                ctx,
                fragment,
                &label,
                crate::emitters::azure::helpers::ProfileGrants {
                    resource_type: &resource_type,
                    context: crate::emitters::azure::helpers::permission_context(&label)
                        .with_resource_name(format!(
                            "${{local.resource_prefix}}-{}",
                            ctx.resource_id
                        )),
                    scope: None,
                },
            )
        }
        _ => Ok(()),
    }
}

fn emit_azure_setup_resource_role_definitions(
    per_resource: &mut IndexMap<String, TfFragment>,
    stack: &Stack,
    settings: &StackSettings,
) -> Result<()> {
    let Some((_resource_id, fragment)) = per_resource.iter_mut().next() else {
        return Ok(());
    };

    crate::emitters::azure::helpers::emit_setup_resource_role_definitions(
        stack,
        fragment,
        settings.signing.is_some(),
    )
}

fn dedupe_gcp_support_resources(per_resource: &mut IndexMap<String, TfFragment>) -> Result<()> {
    let iam_member_counts = gcp_iam_member_counts(per_resource);
    let mut seen_custom_roles = HashSet::new();
    let mut seen_iam_member_grants = HashSet::new();
    let mut seen_resource_addresses: IndexMap<String, Block> = IndexMap::new();

    for fragment in per_resource.values_mut() {
        let mut retained = Vec::with_capacity(fragment.resource_blocks.len());
        for mut resource in std::mem::take(&mut fragment.resource_blocks) {
            if resource.identifier.as_str() != "resource" {
                retained.push(resource);
                continue;
            }

            let iam_member_grant_key = gcp_iam_member_grant_key(&resource);
            if let Some(grant_key) = &iam_member_grant_key {
                let counts = iam_member_counts.get(grant_key).ok_or_else(|| {
                    AlienError::new(ErrorData::GenericError {
                        message: format!(
                            "missing collected count expressions for GCP IAM grant '{grant_key}'"
                        ),
                    })
                })?;
                set_resource_count(&mut resource, combined_count_expression(counts)?);
            }

            let Some(provider_type) = resource.labels.first().map(|label| label.as_str()) else {
                retained.push(resource);
                continue;
            };

            let Some(label) = resource.labels.get(1).map(|label| label.as_str()) else {
                retained.push(resource);
                continue;
            };

            let address = format!("{provider_type}.{label}");
            if let Some(existing) = seen_resource_addresses.get_mut(&address) {
                if existing != &resource {
                    if provider_type == "google_project_iam_custom_role" {
                        merge_gcp_custom_role_permissions(existing, &resource)?;
                    } else {
                        return Err(AlienError::new(ErrorData::GenericError {
                            message: format!(
                                "generated conflicting Terraform resources for GCP support resource '{address}'"
                            ),
                        }));
                    }
                }
                continue;
            }
            seen_resource_addresses.insert(address, resource.clone());

            if provider_type == "google_project_iam_custom_role" {
                if seen_custom_roles.insert(label.to_string()) {
                    retained.push(resource);
                }
                continue;
            }

            if let Some(grant_key) = iam_member_grant_key {
                if seen_iam_member_grants.insert(grant_key) {
                    retained.push(resource);
                }
                continue;
            }

            retained.push(resource);
        }
        fragment.resource_blocks = retained;
    }

    // Each permission set can contribute actions to the same project custom role. The first
    // fragment owns the Terraform block; replace it with the complete union after every
    // contributor has been visited.
    for fragment in per_resource.values_mut() {
        for resource in &mut fragment.resource_blocks {
            if resource
                .labels
                .first()
                .is_some_and(|label| label.as_str() == "google_project_iam_custom_role")
            {
                if let Some(label) = resource.labels.get(1) {
                    if let Some(merged) = seen_resource_addresses.get(&format!(
                        "google_project_iam_custom_role.{}",
                        label.as_str()
                    )) {
                        *resource = merged.clone();
                    }
                }
            }
        }
    }

    Ok(())
}

/// Azure accepts one role assignment per scope, role and principal, whatever it is named:
/// a second one fails the apply with `RoleAssignmentExists`. Resources render their grants
/// independently, so grants at a shared scope (for example `storage/heartbeat`'s Reader on
/// the storage account, requested by every Storage) repeat with different names. Keep the
/// first, which keeps the address it has always had, and let it exist while any of the
/// resources that requested it is enabled.
fn dedupe_azure_role_assignments(per_resource: &mut IndexMap<String, TfFragment>) -> Result<()> {
    let mut counts_by_grant: IndexMap<String, Option<Vec<Expression>>> = IndexMap::new();
    for resource in per_resource
        .values()
        .flat_map(|fragment| &fragment.resource_blocks)
    {
        let Some(grant_key) = azure_role_assignment_grant_key(resource) else {
            continue;
        };
        let count = resource_count(resource);
        let counts = counts_by_grant
            .entry(grant_key)
            .or_insert_with(|| count.clone().map(|count| vec![count]));
        match (count, counts.as_mut()) {
            (None, _) => *counts = None,
            (Some(count), Some(existing)) if !existing.contains(&count) => existing.push(count),
            _ => {}
        }
    }

    let mut emitted = HashSet::new();
    for fragment in per_resource.values_mut() {
        let mut retained = Vec::with_capacity(fragment.resource_blocks.len());
        for mut resource in std::mem::take(&mut fragment.resource_blocks) {
            if let Some(grant_key) = azure_role_assignment_grant_key(&resource) {
                if !emitted.insert(grant_key.clone()) {
                    continue;
                }
                let counts = counts_by_grant.get(&grant_key).ok_or_else(|| {
                    AlienError::new(ErrorData::GenericError {
                        message: format!(
                            "missing collected count expressions for Azure role assignment '{grant_key}'"
                        ),
                    })
                })?;
                set_resource_count(&mut resource, combined_count_expression(counts)?);
            }
            retained.push(resource);
        }
        fragment.resource_blocks = retained;
    }
    Ok(())
}

/// Everything that makes two assignments the same grant: the whole body except the
/// assignment's own name and its count and dependencies.
fn azure_role_assignment_grant_key(resource: &Block) -> Option<String> {
    if resource.identifier.as_str() != "resource"
        || resource.labels.first()?.as_str() != "azurerm_role_assignment"
    {
        return None;
    }
    let grant_body = resource
        .body
        .iter()
        .filter(|structure| {
            !matches!(
                structure,
                Structure::Attribute(attribute)
                    if matches!(attribute.key.as_str(), "name" | "count" | "depends_on")
            )
        })
        .collect::<Vec<_>>();
    Some(format!("{grant_body:?}"))
}

fn merge_gcp_custom_role_permissions(existing: &mut Block, incoming: &Block) -> Result<()> {
    // Several permission sets can share a cloud role ID. Their human labels may differ,
    // while the role identity and creation settings must agree. Keep the first label and
    // combine the effective permissions before Terraform sees the role.
    let without_permission_details = |resource: &Block| {
        let mut resource = resource.clone();
        resource.body.0.retain(|structure| {
            !matches!(
                structure,
                Structure::Attribute(attribute)
                    if matches!(attribute.key.as_str(), "permissions" | "title" | "description")
            )
        });
        resource
    };
    if without_permission_details(existing) != without_permission_details(incoming) {
        return Err(AlienError::new(ErrorData::GenericError {
            message: format!(
                "generated conflicting Terraform definitions for GCP custom role {:?}",
                existing.labels
            ),
        }));
    }
    let permissions = |resource: &Block| -> Result<Vec<String>> {
        let Some(Expression::Array(values)) = resource.body.0.iter().find_map(|structure| {
            if let Structure::Attribute(attribute) = structure {
                (attribute.key.as_str() == "permissions").then_some(&attribute.expr)
            } else {
                None
            }
        }) else {
            return Err(AlienError::new(ErrorData::GenericError {
                message: "generated GCP custom role has no permissions array".into(),
            }));
        };
        values
            .iter()
            .map(|value| match value {
                Expression::String(permission) => Ok(permission.clone()),
                _ => Err(AlienError::new(ErrorData::GenericError {
                    message: "generated GCP custom role permission is not a string".into(),
                })),
            })
            .collect()
    };
    let mut merged = permissions(existing)?;
    for permission in permissions(incoming)? {
        if !merged.contains(&permission) {
            merged.push(permission);
        }
    }
    merged.sort();
    for structure in &mut existing.body.0 {
        if let Structure::Attribute(attribute) = structure {
            if attribute.key.as_str() == "permissions" {
                attribute.expr =
                    Expression::Array(merged.into_iter().map(Expression::String).collect());
                break;
            }
        }
    }
    Ok(())
}

fn gcp_iam_member_counts(
    per_resource: &IndexMap<String, TfFragment>,
) -> IndexMap<String, Option<Vec<Expression>>> {
    let mut counts_by_grant = IndexMap::new();

    for resource in per_resource
        .values()
        .flat_map(|fragment| &fragment.resource_blocks)
    {
        let Some(grant_key) = gcp_iam_member_grant_key(resource) else {
            continue;
        };
        let count = resource_count(resource);
        let counts = counts_by_grant
            .entry(grant_key)
            .or_insert_with(|| count.clone().map(|count| vec![count]));

        let Some(count) = count else {
            *counts = None;
            continue;
        };
        let Some(existing) = counts.as_mut() else {
            continue;
        };
        if !existing.contains(&count) {
            existing.push(count);
        }
    }

    counts_by_grant
}

fn gcp_iam_member_grant_key(resource: &Block) -> Option<String> {
    if resource.identifier.as_str() != "resource" {
        return None;
    }
    let provider_type = resource.labels.first()?.as_str();
    if !provider_type.ends_with("_iam_member") {
        return None;
    }
    let grant_body = resource
        .body
        .iter()
        .filter(|structure| !is_count_attribute(structure))
        .collect::<Vec<_>>();
    Some(format!("{provider_type}:{grant_body:?}"))
}

fn resource_count(resource: &Block) -> Option<Expression> {
    resource
        .body
        .attributes()
        .find(|attribute| attribute.key.as_str() == "count")
        .map(|attribute| attribute.expr.clone())
}

fn combined_count_expression(counts: &Option<Vec<Expression>>) -> Result<Option<Expression>> {
    let Some(counts) = counts else {
        return Ok(None);
    };
    if counts.is_empty() {
        return Err(AlienError::new(ErrorData::GenericError {
            message: "cannot combine an empty set of count expressions".to_string(),
        }));
    }
    if counts.len() == 1 {
        return Ok(Some(counts[0].clone()));
    }

    let mut max = hcl::expr::FuncCall::builder(Identifier::sanitized("max"));
    for count in counts {
        max = max.arg(count.clone());
    }
    Ok(Some(Expression::FuncCall(Box::new(max.build()))))
}

fn set_resource_count(resource: &mut Block, count: Option<Expression>) {
    let mut body: Vec<Structure> = std::mem::take(&mut resource.body)
        .into_iter()
        .filter(|structure| !is_count_attribute(structure))
        .collect();
    if let Some(count) = count {
        body.insert(0, attr("count", count));
    }
    resource.body = Body::from(body);
}

fn is_count_attribute(structure: &Structure) -> bool {
    matches!(
        structure,
        Structure::Attribute(attribute) if attribute.key.as_str() == "count"
    )
}

fn fragment_to_body(fragment: TfFragment) -> Body {
    let mut structures: Vec<Structure> = fragment
        .variable_blocks
        .into_iter()
        .chain(fragment.moved_blocks)
        .map(Structure::Block)
        .collect();
    for ephemeral_block in fragment.ephemeral_blocks {
        structures.push(Structure::Block(ephemeral_block));
    }
    for data_block in fragment.data_blocks {
        structures.push(Structure::Block(data_block));
    }
    for resource_block in fragment.resource_blocks {
        structures.push(Structure::Block(resource_block));
    }
    Body::from(structures)
}

fn apply_resource_dependencies(stack: &Stack, per_resource: &mut IndexMap<String, TfFragment>) {
    let dependency_addresses: IndexMap<String, Vec<Expression>> = per_resource
        .iter()
        .map(|(resource_id, fragment)| {
            let addresses = fragment
                .resource_blocks
                .iter()
                // Management policies may reference resources that depend on its identity.
                // Preserve their own references without making all dependents wait for them.
                .filter(|block| {
                    !(stack.resources.get(resource_id).is_some_and(|entry| {
                        entry.config.resource_type() == RemoteStackManagement::RESOURCE_TYPE
                    }) && block.labels().first().is_some_and(|label| {
                        label.as_str().starts_with("aws_iam_") && label.as_str() != "aws_iam_role"
                    }))
                })
                .filter_map(resource_address)
                .collect();
            (resource_id.clone(), addresses)
        })
        .collect();
    for (resource_id, entry) in stack.resources() {
        let Some(fragment) = per_resource.get_mut(resource_id) else {
            continue;
        };

        let mut depends_on = Vec::new();
        for dependency in &entry.dependencies {
            if dependency.id() == resource_id {
                continue;
            }
            // Management waits for the network only so direct setup renders its policy from
            // the finished network. The module's policies reference the network's IDs, which
            // already orders them; the edge would also take management's IAM out of the
            // network's destroy-IAM-last ordering.
            if entry.config.resource_type() == RemoteStackManagement::RESOURCE_TYPE
                && dependency.resource_type() == &Network::RESOURCE_TYPE
            {
                continue;
            }
            // Remote Bindings is an executor-ordering dependency: direct setup must create the
            // identity before a resource controller can attach its exact grant. Generated setup
            // expresses that relationship on the grant resource itself, which depends on both
            // the identity and the physical resource. Making the physical resource depend on the
            // identity adds noise and needlessly serializes otherwise-independent creation.
            if stack
                .resources
                .get(dependency.id())
                .is_some_and(|entry| entry.config.downcast_ref::<RemoteBindings>().is_some())
            {
                continue;
            }
            let addresses = dependency_addresses.get(dependency.id());
            if let Some(addresses) = addresses {
                for address in addresses {
                    if !depends_on.contains(address) {
                        depends_on.push(address.clone());
                    }
                }
            }
        }

        if depends_on.is_empty() {
            continue;
        }

        for resource in &mut fragment.resource_blocks {
            if !resource_inherits_stack_resource_dependencies(resource) {
                continue;
            }
            upsert_depends_on(resource, &depends_on);
        }
        // Existing/default network lookups also need the provider API enabled.
        // Defer those reads until setup completes the network's prerequisites.
        if entry.config.resource_type() == Network::RESOURCE_TYPE {
            for data in &mut fragment.data_blocks {
                upsert_depends_on(data, &depends_on);
            }
        }
    }
}

/// Lambda deletes a worker's Hyperplane ENI with the function's execution
/// role and its permissions. If those are destroyed first, the ENI stays and
/// the private subnets and workload security group it sits in can never be
/// destroyed. The created network's private subnets and security groups
/// therefore depend on every IAM role and policy, so Terraform destroys IAM
/// last. IAM resources that already reference the network, such as an IRSA
/// role trusting a cluster placed in it, are skipped to avoid a cycle.
fn apply_aws_network_iam_dependency(
    stack: &Stack,
    locals: &IndexMap<String, Expression>,
    per_resource: &mut IndexMap<String, TfFragment>,
) {
    const IAM_TYPES: [&str; 4] = [
        "aws_iam_role",
        "aws_iam_role_policy",
        "aws_iam_role_policy_attachment",
        "aws_iam_policy",
    ];
    let Some(network_id) = stack.resources().find_map(|(resource_id, entry)| {
        (entry.config.resource_type() == Network::RESOURCE_TYPE).then_some(resource_id)
    }) else {
        return;
    };
    let holds_worker_enis =
        |resource: &Block| match resource.labels.first().map(|label| label.as_str()) {
            Some("aws_subnet") => resource
                .labels
                .get(1)
                .is_some_and(|label| label.as_str().ends_with("_private")),
            Some("aws_security_group") => true,
            _ => false,
        };
    let targets: Vec<String> = per_resource
        .get(network_id)
        .into_iter()
        .flat_map(|fragment| fragment.resource_blocks.iter())
        .filter(|resource| holds_worker_enis(resource))
        .filter_map(resource_address_text)
        .collect();
    if targets.is_empty() {
        return;
    }

    // Metadata reads can connect a grant back to the network. Follow those
    // edges before adding reverse teardown dependencies to avoid a cycle.
    let rendered: Vec<(String, String)> = per_resource
        .values()
        .flat_map(|fragment| fragment.resource_blocks.iter().chain(&fragment.data_blocks))
        .filter_map(|resource| {
            let address = if resource.identifier.as_str() == "data" {
                format!(
                    "data.{}.{}",
                    resource.labels.first()?.as_str(),
                    resource.labels.get(1)?.as_str()
                )
            } else {
                resource_address_text(resource)?
            };
            let body = hcl::format::to_string(&resource.body).ok()?;
            Some((address, body))
        })
        // A grant can also reach the network through a local.
        .chain(locals.iter().filter_map(|(name, value)| {
            Some((format!("local.{name}"), hcl::format::to_string(value).ok()?))
        }))
        .collect();
    let direct_dependencies: IndexMap<&str, Vec<&str>> = rendered
        .iter()
        .map(|(address, body)| {
            let dependencies = rendered
                .iter()
                .map(|(other, _)| other.as_str())
                .filter(|other| *other != address && references_address(body, other))
                .collect();
            (address.as_str(), dependencies)
        })
        .collect();
    let reaches_target = |start: &str| -> bool {
        let mut pending = vec![start];
        let mut seen = std::collections::HashSet::new();
        while let Some(address) = pending.pop() {
            if !seen.insert(address) {
                continue;
            }
            if targets.iter().any(|target| target == address) {
                return true;
            }
            pending.extend(
                direct_dependencies
                    .get(address)
                    .into_iter()
                    .flatten()
                    .copied(),
            );
        }
        false
    };
    let iam_addresses: Vec<Expression> = rendered
        .iter()
        .filter(|(address, _)| {
            IAM_TYPES
                .iter()
                .any(|provider_type| address.starts_with(&format!("{provider_type}.")))
                && !reaches_target(address)
        })
        .filter_map(|(address, _)| {
            let (provider_type, label) = address.split_once('.')?;
            Some(expr::traversal([provider_type, label]))
        })
        .collect();
    if iam_addresses.is_empty() {
        return;
    }
    let Some(fragment) = per_resource.get_mut(network_id) else {
        return;
    };
    for resource in &mut fragment.resource_blocks {
        if holds_worker_enis(resource) {
            upsert_depends_on(resource, &iam_addresses);
        }
    }
}

fn resource_address_text(resource: &Block) -> Option<String> {
    if resource.identifier.as_str() != "resource" {
        return None;
    }
    Some(format!(
        "{}.{}",
        resource.labels.first()?.as_str(),
        resource.labels.get(1)?.as_str()
    ))
}

/// Whether rendered HCL mentions `address` as a whole reference and not as a
/// prefix of a longer label.
fn references_address(body: &str, address: &str) -> bool {
    body.match_indices(address).any(|(index, _)| {
        body[index + address.len()..]
            .chars()
            .next()
            .is_none_or(|next| !(next.is_alphanumeric() || next == '_'))
    })
}

fn apply_azure_resource_group_dependency(
    stack: &Stack,
    labels: &IndexMap<String, String>,
    per_resource: &mut IndexMap<String, TfFragment>,
) {
    let Some((resource_group_id, resource_group_label)) =
        stack.resources().find_map(|(resource_id, entry)| {
            if entry.config.resource_type().as_ref() != "azure_resource_group" {
                return None;
            }
            Some((resource_id.as_str(), labels.get(resource_id)?.as_str()))
        })
    else {
        return;
    };

    let dependency = expr::traversal(["azurerm_resource_group", resource_group_label]);
    for (resource_id, entry) in stack.resources() {
        if entry.config.resource_type().as_ref() == "service_activation" {
            continue;
        }
        let Some(fragment) = per_resource.get_mut(resource_id) else {
            continue;
        };
        for resource in &mut fragment.resource_blocks {
            // The group's own fragment also holds the stack-wide setup role definitions
            // (see `emit_azure_setup_resource_role_definitions`), which are scoped to it.
            if resource_id == resource_group_id
                && is_resource_block(resource, "azurerm_resource_group", resource_group_label)
            {
                continue;
            }
            upsert_depends_on(resource, std::slice::from_ref(&dependency));
        }
    }
}

fn is_resource_block(resource: &Block, provider_type: &str, label: &str) -> bool {
    resource.identifier.as_str() == "resource"
        && resource.labels.first().map(|value| value.as_str()) == Some(provider_type)
        && resource.labels.get(1).map(|value| value.as_str()) == Some(label)
}

fn resource_address(resource: &Block) -> Option<Expression> {
    if resource.identifier.as_str() != "resource" {
        return None;
    }
    let provider_type = resource.labels.first()?.as_str();
    let label = resource.labels.get(1)?.as_str();
    Some(expr::traversal([provider_type, label]))
}

fn has_resource_type(per_resource: &IndexMap<String, TfFragment>, resource_type: &str) -> bool {
    per_resource
        .values()
        .flat_map(|fragment| fragment.resource_blocks.iter())
        .any(|resource| {
            resource.identifier.as_str() == "resource"
                && resource
                    .labels
                    .first()
                    .map(|label| label.as_str() == resource_type)
                    .unwrap_or(false)
        })
}

fn stack_has_resource_type(stack: &Stack, resource_type: alien_core::ResourceType) -> bool {
    stack
        .resources()
        .any(|(_, entry)| entry.config.resource_type() == resource_type)
}

fn resource_inherits_stack_resource_dependencies(resource: &Block) -> bool {
    !is_gcp_iam_support_resource(resource)
}

fn is_gcp_iam_support_resource(resource: &Block) -> bool {
    if resource.identifier.as_str() != "resource" {
        return false;
    }

    let Some(provider_type) = resource.labels.first().map(|label| label.as_str()) else {
        return false;
    };

    provider_type == "google_project_iam_custom_role" || provider_type.ends_with("_iam_member")
}

fn gcp_iam_resource_addresses(per_resource: &IndexMap<String, TfFragment>) -> Vec<Expression> {
    per_resource
        .values()
        .flat_map(|fragment| fragment.resource_blocks.iter())
        .filter(|resource| {
            if resource.identifier.as_str() != "resource" {
                return false;
            }
            let Some(provider_type) = resource.labels.first().map(|label| label.as_str()) else {
                return false;
            };
            matches!(
                provider_type,
                "google_project_iam_member"
                    | "google_service_account_iam_member"
                    // The grant that admits a remote caller: registration must not report success
                    // while it is still propagating, or the caller's first call is a 403.
                    | "google_vertex_ai_reasoning_engine_iam_member"
            )
        })
        .filter_map(resource_address)
        .collect()
}

fn gcp_iam_propagation_body(depends_on: &[Expression]) -> Body {
    Body::from(vec![Structure::Block(resource_block(
        "time_sleep",
        "gcp_iam_propagation",
        [
            attr("create_duration", Expression::String("120s".to_string())),
            attr("depends_on", Expression::Array(depends_on.to_vec())),
        ],
    ))])
}

fn upsert_depends_on(resource: &mut Block, depends_on: &[Expression]) {
    for structure in &mut resource.body.0 {
        if let Structure::Attribute(attribute) = structure {
            if attribute.key.as_str() == "depends_on" {
                if let Expression::Array(existing) = &mut attribute.expr {
                    for dependency in depends_on {
                        if !existing.contains(dependency) {
                            existing.push(dependency.clone());
                        }
                    }
                } else {
                    attribute.expr = Expression::Array(depends_on.to_vec());
                }
                return;
            }
        }
    }

    resource
        .body
        .0
        .push(attr("depends_on", Expression::Array(depends_on.to_vec())));
}

fn body_is_empty(body: &Body) -> bool {
    body.iter().next().is_none()
}

/// The blocks that hold a protected install's signing settings and ledger: setup alone
/// writes the settings. Their names start with `/signed/` (AWS) or `signed-` (GCP), which no
/// management grant on `<prefix>-*` reaches.
///
/// The fingerprint and channel are literals, so the module's digest pins them; the
/// `signing_fingerprint` variable only shows the fingerprint and refuses any other value.
///
/// On Azure the resource group emitter writes the settings tag and the management emitter the
/// ledger, the verifier identity and the deny settings; this adds the verifier's Container App.
fn signing_blocks(
    settings: &StackSettings,
    target: TerraformTarget,
    management_label: Option<&str>,
    application_vaults: &[String],
) -> Result<Vec<Block>> {
    let Some(signing) = &settings.signing else {
        return Ok(Vec::new());
    };
    let fingerprint_variable = signing_fingerprint_variable(&signing.fingerprint);
    let prefix = "${local.resource_prefix}";
    let mut signing_settings = signing.settings("stack")?;
    signing_settings.prefix = prefix.to_string();
    let settings_value = escaped_template(&signing_settings.to_json());
    let ledger_json = alien_signing::Ledger::new(prefix).to_json();
    // Standard SSM parameters and Parameter Manager versions hold far more than this; the
    // ledger keeps heads only. A prefix is at most 128 characters.
    for (name, json) in [
        ("settings", signing_settings.to_json()),
        ("ledger", ledger_json.clone()),
    ] {
        if json.replace(prefix, &"x".repeat(128)).len() > 4096 {
            return Err(AlienError::new(ErrorData::TemplateSerializationFailed {
                format: "Terraform".to_string(),
                reason: format!("the signing {name} could pass 4096 bytes"),
            }));
        }
    }
    let ledger_value = escaped_template(&ledger_json);
    match target {
        TerraformTarget::Aws => Ok([
            vec![fingerprint_variable],
            aws_management_limits_blocks(management_label, application_vaults),
            vec![
                resource_block(
                    "aws_ssm_parameter",
                    "signing_fingerprint",
                    [
                        attr(
                            "name",
                            expr::template(alien_signing::settings::names::aws_settings(prefix)),
                        ),
                        attr("type", Expression::String("String".to_string())),
                        attr("tier", Expression::String("Standard".to_string())),
                        attr("value", settings_value),
                    ],
                ),
                resource_block(
                    "aws_ssm_parameter",
                    "signing_state",
                    [
                        attr(
                            "name",
                            expr::template(alien_signing::settings::names::aws_ledger(prefix)),
                        ),
                        attr("type", Expression::String("String".to_string())),
                        attr("tier", Expression::String("Standard".to_string())),
                        attr("value", ledger_value),
                        // Setup writes the empty ledger once; from then on only the verifier
                        // writes it, and it only rises. Without this, the next apply (a setup
                        // update) would write the empty ledger back and let an install accept
                        // releases older than the ones it already ran.
                        nested(block(
                            "lifecycle",
                            [attr(
                                "ignore_changes",
                                Expression::Array(vec![expr::raw("value")]),
                            )],
                        )),
                    ],
                ),
            ],
        ]
        .concat()),
        TerraformTarget::Gcp => {
            let settings_label = "signing_fingerprint";
            Ok(vec![
                fingerprint_variable,
                resource_block(
                    "google_parameter_manager_parameter",
                    settings_label,
                    [
                        attr("project", expr::raw("var.gcp_project")),
                        attr(
                            "parameter_id",
                            expr::template(alien_signing::settings::names::gcp_settings(prefix)),
                        ),
                        attr("format", Expression::String("JSON".to_string())),
                    ],
                ),
                resource_block(
                    "google_parameter_manager_parameter_version",
                    settings_label,
                    [
                        attr(
                            "parameter",
                            expr::traversal([
                                "google_parameter_manager_parameter",
                                settings_label,
                                "id",
                            ]),
                        ),
                        attr("parameter_version_id", Expression::String("v1".to_string())),
                        attr("parameter_data", settings_value),
                    ],
                ),
                // The ledger is a secret, not a parameter: the verifier adds a version per
                // release, and deleting a secret takes its versions along, so teardown
                // finishes; Parameter Manager refuses to delete a parameter with versions.
                resource_block(
                    "google_secret_manager_secret",
                    "signing_state",
                    [
                        attr("project", expr::raw("var.gcp_project")),
                        attr(
                            "secret_id",
                            expr::template(alien_signing::settings::names::gcp_ledger(prefix)),
                        ),
                        nested(block(
                            "replication",
                            [nested(block("auto", Vec::<Structure>::new()))],
                        )),
                    ],
                ),
                resource_block(
                    "google_secret_manager_secret_version",
                    "signing_state",
                    [
                        attr(
                            "secret",
                            expr::traversal([
                                "google_secret_manager_secret",
                                "signing_state",
                                "id",
                            ]),
                        ),
                        attr("secret_data", ledger_value),
                    ],
                ),
            ])
        }
        TerraformTarget::Azure => Ok(vec![fingerprint_variable]),
        TerraformTarget::Eks | TerraformTarget::Gke | TerraformTarget::Aks => {
            Err(AlienError::new(ErrorData::OperationNotSupported {
                operation: format!("protect a {} install through Terraform", target.name()),
                reason: "on Kubernetes the chart's signing values hold the settings".to_string(),
            }))
        }
    }
}

/// The limits on a protected AWS install's management role, `<prefix>-management-limits`; the
/// same as the CloudFormation template's.
fn aws_management_limits_blocks(
    management_label: Option<&str>,
    application_vaults: &[String],
) -> Vec<Block> {
    let prefix = "${local.resource_prefix}";
    let account = "${data.aws_caller_identity.current.account_id}";
    let region = "${data.aws_region.current.region}";
    let verifier = signing_limits::aws_verifier_name(prefix);
    let mut blocks = Vec::new();
    if let Some(management) = management_label {
        blocks.push(resource_block(
            "aws_iam_policy",
            "management_limits",
            [
                attr(
                    "name",
                    expr::template(signing_limits::aws_management_limits_name(prefix)),
                ),
                attr(
                    "description",
                    expr::template(format!(
                        "Limits that hold even if another policy grants more: only this module changes what the install trusts; only {verifier} changes what runs; machines boot only the publisher's images."
                    )),
                ),
                attr(
                    "policy",
                    crate::emitters::aws::helpers::jsonencode_policy_value(
                        signing_limits::aws_management_limits(
                            prefix,
                            account,
                            region,
                            application_vaults,
                        ),
                    ),
                ),
            ],
        ));
        blocks.push(resource_block(
            "aws_iam_role_policy_attachment",
            "management_limits",
            [
                attr(
                    "role",
                    expr::traversal(["aws_iam_role", management, "name"]),
                ),
                attr(
                    "policy_arn",
                    expr::traversal(["aws_iam_policy", "management_limits", "arn"]),
                ),
            ],
        ));
    }
    blocks
}

/// A quoted template whose value is `text` (JSON, a CEL condition), keeping its `${...}`
/// interpolations.
pub(crate) fn escaped_template(text: &str) -> Expression {
    expr::template(text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Variable that shows a protected install's signing fingerprint and accepts only that value.
pub const SIGNING_FINGERPRINT_VARIABLE: &str = "signing_fingerprint";

fn signing_fingerprint_variable(fingerprint: &str) -> Block {
    let literal = serde_json::Value::String(fingerprint.to_string()).to_string();
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String(SIGNING_FINGERPRINT_VARIABLE.to_string())],
        body: Body::from(vec![
            attr("type", expr::raw("string")),
            attr(
                "description",
                Expression::String(
                    "Only software and settings signed with the vendor's keys run here. Check that this matches the fingerprint on the vendor's security page."
                        .to_string(),
                ),
            ),
            attr("default", Expression::String(fingerprint.to_string())),
            nested(block(
                "validation",
                [
                    attr(
                        "condition",
                        expr::raw(format!("var.{SIGNING_FINGERPRINT_VARIABLE} == {literal}")),
                    ),
                    attr(
                        "error_message",
                        Expression::String(
                            "This module runs only software signed with one fingerprint; it can't be changed."
                                .to_string(),
                        ),
                    ),
                ],
            )),
        ]),
    }
}

fn resource_label_for_file<'a>(
    labels: &'a IndexMap<String, String>,
    resource_id: &'a str,
) -> &'a str {
    labels
        .get(resource_id)
        .map(String::as_str)
        .unwrap_or(resource_id)
}

/// Run `terraform fmt -recursive -write=true` over a temp dir of the
/// rendered files, then read them back. Silently no-ops if `terraform` is
/// not on PATH. Errors are silently ignored \u2014 the raw hcl-rs output is
/// itself valid HCL.
fn format_with_terraform(module: &mut ModuleFiles) -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    for (path, contents) in module.iter() {
        if !path.ends_with(".tf") {
            continue;
        }
        std::fs::write(dir.path().join(path), contents)?;
    }

    let status = std::process::Command::new("terraform")
        .args(["fmt", "-recursive", "-write=true"])
        .current_dir(dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    if !matches!(status, Ok(status) if status.success()) {
        return Ok(());
    }

    for path in module.files.keys().cloned().collect::<Vec<_>>() {
        if !path.ends_with(".tf") {
            continue;
        }
        let formatted = std::fs::read_to_string(dir.path().join(&path))?;
        module.files.insert(path, formatted);
    }
    Ok(())
}

pub(crate) fn render_body(body: Body) -> Result<String> {
    hcl::format::to_string(&body)
        .into_alien_error()
        .map_err(|err| {
            AlienError::new(ErrorData::TemplateSerializationFailed {
                format: "Terraform HCL".to_string(),
                reason: err.to_string(),
            })
        })
}

fn versions_body(
    target: TerraformTarget,
    registration: Option<&TerraformRegistration>,
    include_time_provider: bool,
    include_kubernetes_provider: bool,
    include_helm_provider: bool,
    include_azapi_provider: bool,
    include_awscc_provider: bool,
    include_google_beta_provider: bool,
    include_tls_provider: bool,
    include_ephemeral: bool,
    include_removed: bool,
    include_azure_lifecycle: bool,
    include_input_conditions: bool,
) -> Body {
    // Conditional imports need a patched OpenTofu reader (1.11.0 rejects
    // variables in import.for_each). Keep one minimum for both setup CLIs.
    let required_version = if include_azure_lifecycle {
        ">= 1.11.1"
    } else if include_ephemeral {
        ">= 1.11.0"
    } else if include_input_conditions || matches!(target, TerraformTarget::Eks) {
        ">= 1.9.0"
    } else if include_removed {
        ">= 1.7.0"
    } else {
        ">= 1.5.0"
    };
    let mut required: Vec<Structure> = vec![attr(
        "required_version",
        Expression::String(required_version.to_string()),
    )];

    let mut provider_attrs: Vec<Structure> = Vec::new();
    if matches!(target.cloud_platform(), alien_core::Platform::Aws) {
        provider_attrs.push(attr("aws", provider_requirement("aws")));
        if include_awscc_provider {
            provider_attrs.push(attr("awscc", provider_requirement("awscc")));
        }
    }
    if matches!(target.cloud_platform(), alien_core::Platform::Gcp) {
        provider_attrs.push(attr("google", provider_requirement("google")));
        if include_google_beta_provider {
            // The floor is where `google_vertex_ai_reasoning_engine` exists.
            provider_attrs.push(attr("google-beta", provider_requirement("google-beta")));
        }
    }
    if matches!(target.cloud_platform(), alien_core::Platform::Azure) {
        // Upper bound deliberate: an open-ended constraint promises every future
        // major works, and azurerm 5 renamed arguments we emit. Raise it once the
        // emitters are ported, rather than letting a release decide for us.
        provider_attrs.push(attr("azurerm", provider_requirement("azurerm")));
        if include_azapi_provider {
            // Bounded for the same reason as azurerm, and more sharply: the sandbox group is a
            // preview type, and a major bump is free to change what `body` accepts.
            provider_attrs.push(attr("azapi", provider_requirement("azapi")));
        }
    }
    if include_tls_provider || matches!(target, TerraformTarget::Eks) {
        provider_attrs.push(attr("tls", provider_requirement("tls")));
    }
    if include_time_provider {
        provider_attrs.push(attr("time", provider_requirement("time")));
    }
    if include_kubernetes_provider {
        provider_attrs.push(attr("kubernetes", provider_requirement("kubernetes")));
    }
    if include_helm_provider {
        provider_attrs.push(attr("helm", provider_requirement("helm")));
    }
    provider_attrs.push(attr("random", provider_requirement("random")));
    if let Some(registration) = registration {
        provider_attrs.push(attr(
            &registration.provider_name,
            provider_decl_attr(
                &registration.provider_source,
                &format!("= {}", registration.provider_version),
            ),
        ));
    }
    required.push(nested(Block {
        identifier: Identifier::sanitized("required_providers"),
        labels: vec![],
        body: Body::from(provider_attrs),
    }));

    let terraform_block = Block {
        identifier: Identifier::sanitized("terraform"),
        labels: vec![],
        body: Body::from(required),
    };

    Body::from(vec![Structure::Block(terraform_block)])
}

/// Every provider the generated stacks can declare: local name, source and version constraint.
/// `scripts/terraform-provider-mirror.sh` mirrors exactly these for CI, and
/// `provider_mirror_matches_generator_requirements` keeps the two in sync.
pub(crate) const PROVIDER_REQUIREMENTS: &[(&str, &str, &str)] = &[
    ("aws", "hashicorp/aws", ">= 6.70"),
    ("awscc", "hashicorp/awscc", ">= 1.0"),
    ("tls", "hashicorp/tls", ">= 4.0"),
    // 7.37 supports the Cloud SQL PSC DNS setting emitted by database extensions;
    // it also includes grow-only disk planning introduced in 7.4.
    ("google", "hashicorp/google", ">= 7.37"),
    ("google-beta", "hashicorp/google-beta", ">= 6.0"),
    ("azurerm", "hashicorp/azurerm", ">= 4.75, < 5.0"),
    ("azapi", "Azure/azapi", ">= 2.6, < 3.0"),
    ("time", "hashicorp/time", ">= 0.9"),
    ("kubernetes", "hashicorp/kubernetes", ">= 2.30"),
    ("helm", "hashicorp/helm", ">= 3.0"),
    ("random", "hashicorp/random", ">= 3.7.2"),
];

/// The `required_providers` entry for a provider in [`PROVIDER_REQUIREMENTS`].
fn provider_requirement(name: &str) -> Expression {
    let (_, source, version) = PROVIDER_REQUIREMENTS
        .iter()
        .find(|(provider, _, _)| *provider == name)
        .unwrap_or_else(|| panic!("provider '{name}' is not in PROVIDER_REQUIREMENTS"));
    provider_decl_attr(source, version)
}

fn provider_decl_attr(source: &str, version: &str) -> Expression {
    expr::object([
        ("source", Expression::String(source.to_string())),
        ("version", Expression::String(version.to_string())),
    ])
}

fn stack_inputs_for_terraform(stack: &Stack, target: TerraformTarget) -> Vec<StackInputDefinition> {
    let platform = target.deployment_platform();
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
                // store, so no variable (and no state) ever holds them.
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
/// The name comes from the `deployer-secrets` vault's binding: a Parameter Store or
/// Secret Manager prefix, or a Key Vault. On a Kubernetes target the value is a Secret in the
/// release namespace, whatever the cluster's cloud: the output names it, as
/// `alien_core::deployer_secret_location` does for a Kubernetes Secret binding.
/// Resource types the chart binds through its `infrastructure` values.
const CHART_BOUND_TYPES: &[&str] = &[
    "storage",
    "queue",
    "kv",
    "artifact-registry",
    "vault",
    "redis",
];

/// `chart_infrastructure_json`: the chart's `infrastructure` values for the
/// resources this module created, as JSON. Install the chart with it as the
/// `infrastructure` value, or store it in the Secret named by
/// `infrastructureExistingSecret` (key `external-bindings.json`) when a GitOps
/// tool installs the chart. Absent when the module creates none of them.
fn chart_infrastructure_output(value: Option<Expression>) -> Option<(String, Expression, String)> {
    let value = value?;
    Some((
        "chart_infrastructure_json".to_string(),
        expr::jsonencode(value),
        "The Helm chart's `infrastructure` values for the resources this module created, as JSON. Use it as the `infrastructure` value, or as the external-bindings.json key of the Secret named by `infrastructureExistingSecret`.".to_string(),
    ))
}

/// The chart's `infrastructure` values for the resources this module created: one entry per
/// resource, or `None` when the module creates none. The output and the Helm release the module
/// installs both carry this value.
fn chart_infrastructure_value(
    bindings: Vec<(Option<String>, String, Expression)>,
) -> Option<Expression> {
    if bindings.is_empty() {
        return None;
    }
    // A resource gated on an input only has a binding while its gate is true: the
    // entry is left out otherwise, so the value never reads a resource that wasn't created.
    Some(if bindings.iter().all(|(gate, _, _)| gate.is_none()) {
        expr::object(bindings.into_iter().map(|(_, id, binding)| (id, binding)))
    } else {
        crate::emitters::enabled::gated_object(bindings)
    })
}

/// `chart_service_accounts_json`: the chart's `serviceAccountPrefix`, `serviceAccounts` and
/// `managerServiceAccount` values (the cloud identity annotations of the roles this module created), as JSON. Merge it
/// into the chart's values.
fn chart_service_accounts_output(present: bool) -> Option<(String, Expression, String)> {
    if !present {
        return None;
    }
    Some((
        "chart_service_accounts_json".to_string(),
        expr::jsonencode(expr::object([
            // The cloud identities trust service accounts named from the resource prefix.
            ("serviceAccountPrefix", expr::raw("local.resource_prefix")),
            ("serviceAccounts", expr::raw("local.helm_service_accounts")),
            (
                "managerServiceAccount",
                expr::raw("local.helm_manager_service_account"),
            ),
        ])),
        "The Helm chart's `serviceAccountPrefix`, `serviceAccounts` and `managerServiceAccount` values (the cloud identity annotations for the roles this module created, and the prefix their trust policies expect in service account names), as JSON. Merge it into the chart's values. Install into the namespace set in `kubernetes_namespace`.".to_string(),
    ))
}

/// `installer_supplied_bindings`: the resources this module leaves out because the installer
/// binds them to existing infrastructure (id to type).
fn installer_bindings_output(
    bindings: &[(String, String)],
) -> Option<(String, Expression, String)> {
    if bindings.is_empty() {
        return None;
    }
    Some((
        "installer_supplied_bindings".to_string(),
        expr::jsonencode(expr::object(
            bindings
                .iter()
                .map(|(id, kind)| (id.clone(), Expression::String(kind.clone()))),
        )),
        "Resources this module does not create. Supply each one as an `infrastructure` binding when you install the chart; the install fails naming the value when one is missing.".to_string(),
    ))
}

fn installer_bindings_readme(bindings: &[(String, String)]) -> Option<String> {
    if bindings.is_empty() {
        return None;
    }
    let mut note = String::from(
        "\n## Bindings you supply\n\nThis module does not create the resources below. Bind each one to existing infrastructure in the chart's `infrastructure` values (or, for a database, enable the chart-managed one); the install fails naming the value when a binding is missing. The `installer_supplied_bindings` output lists them.\n\n",
    );
    for (id, kind) in bindings {
        note.push_str(&format!("- `{id}` ({kind})\n"));
    }
    Some(note)
}

fn deployer_secret_outputs(
    stack: &Stack,
    target: TerraformTarget,
    deployer_secrets_vault_binding: Option<&Expression>,
) -> Result<Vec<(String, Expression, String)>> {
    // Preflights omit this vault when every deployer input retains a stored value.
    if !stack
        .resources
        .contains_key(alien_core::DEPLOYER_SECRETS_VAULT_ID)
    {
        return Ok(Vec::new());
    }
    let platform = target.deployment_platform();
    let inputs: Vec<&StackInputDefinition> = stack
        .inputs()
        .iter()
        .filter(|input| alien_core::is_deployer_secret_input(input) && input.applies_to(platform))
        .collect();
    if inputs.is_empty() {
        return Ok(Vec::new());
    }

    let binding_field = |field: &str| match deployer_secrets_vault_binding {
        Some(Expression::Object(binding)) => binding.iter().find_map(|(key, value)| {
            matches!(key, hcl::expr::ObjectKey::Identifier(id) if id.as_str() == field)
                .then(|| value.clone())
        }),
        _ => None,
    };
    let missing_vault = || {
        AlienError::new(ErrorData::OperationNotSupported {
            operation: "generate_terraform_module".to_string(),
            reason: format!(
                "deployer secret inputs live in the '{}' vault, which this module does not \
                 emit; run the stack through preflights so the vault is added",
                alien_core::DEPLOYER_SECRETS_VAULT_ID
            ),
        })
    };

    let mut outputs = Vec::with_capacity(inputs.len());
    for input in inputs {
        let vault_key = alien_core::deployer_secret_vault_key(&input.id);
        let (value, description) = if target.is_kubernetes() {
            // The Secret the pods read: the vault prefix the Kubernetes vault controller
            // derives (`<resource prefix>-deployer-secrets`), joined to the key the same way
            // `vault_naming::kubernetes_secret_name` does, including the length limit on the
            // whole name (the prefix is only known when Terraform runs, so `substr` cuts it).
            let tail = alien_core::vault_naming::kubernetes_secret_name_tail(&vault_key);
            (
                expr::object([
                    (
                        "name",
                        expr::raw(format!(
                            "substr(\"${{lower(local.resource_prefix)}}-{}{tail}\", 0, {})",
                            alien_core::DEPLOYER_SECRETS_VAULT_ID,
                            alien_core::vault_naming::KUBERNETES_SECRET_NAME_MAX_CHARS
                        )),
                    ),
                    ("namespace", expr::raw("var.kubernetes_namespace")),
                    (
                        "key",
                        Expression::String(
                            alien_core::vault_naming::KUBERNETES_SECRET_VALUE_KEY.to_string(),
                        ),
                    ),
                ]),
                format!(
                    "Kubernetes Secret (name, namespace and data key) to write the '{}' value \
                     into.",
                    input.label
                ),
            )
        } else if let Some(vault_name) = binding_field("vaultName") {
            (
                expr::object([
                    ("key_vault", vault_name),
                    (
                        "name",
                        Expression::String(alien_core::vault_naming::key_vault_secret_name(
                            &vault_key,
                        )),
                    ),
                ]),
                format!(
                    "Key Vault secret to write the '{}' value into.",
                    input.label
                ),
            )
        } else {
            let prefix = binding_field("vaultPrefix").ok_or_else(missing_vault)?;
            (
                expr::object([(
                    "name",
                    Expression::FuncCall(Box::new(
                        hcl::expr::FuncCall::builder(hcl::Identifier::sanitized("join"))
                            .arg(Expression::String("-".to_string()))
                            .arg(Expression::Array(vec![
                                prefix,
                                Expression::String(vault_key),
                            ]))
                            .build(),
                    )),
                )]),
                format!("Secret to write the '{}' value into.", input.label),
            )
        };
        outputs.push((
            format!(
                "deployer_secret_{}",
                terraform_stack_input_variable_name(input).trim_start_matches("input_")
            ),
            value,
            description,
        ));
    }
    Ok(outputs)
}

fn validate_stack_inputs_for_terraform(inputs: &[StackInputDefinition]) -> Result<()> {
    // Distinct ids can normalize to the same variable name (`fooBar` and
    // `foo_bar` both become `input_foo_bar`); the second declaration would
    // silently shadow the first, so both values — gates included — would read
    // from one variable.
    let mut ids_by_variable: std::collections::HashMap<String, &str> =
        std::collections::HashMap::new();
    for input in inputs {
        let variable = terraform_stack_input_variable_name(input);
        if let Some(previous_id) = ids_by_variable.insert(variable.clone(), input.id.as_str()) {
            return Err(AlienError::new(ErrorData::OperationNotSupported {
                operation: "generate_terraform_module".to_string(),
                reason: format!(
                    "stack inputs '{previous_id}' and '{}' both normalize to Terraform \
                     variable '{variable}'; rename one so every input keeps its own variable",
                    input.id
                ),
            }));
        }
    }

    Ok(())
}

fn stack_input_description(label: &str, description: &str) -> String {
    let label = label.trim_end();
    if label.is_empty() {
        return description.to_string();
    }
    if description.is_empty() {
        return label.to_string();
    }
    let separator = if label.ends_with(['.', '!', '?', ':']) {
        " "
    } else {
        ". "
    };
    format!("{label}{separator}{description}")
}

fn terraform_stack_input_variable_name(input: &StackInputDefinition) -> String {
    stack_input_variable_name(&input.id)
}

/// The gate a resource's blocks and registration entry follow: its own `enabled_when`, or, for
/// the network the preflight added to a Kubernetes module, whether the manager will expect it.
///
/// An existing cluster is already attached to a network, so the manager prepares a stack with no
/// network for it and setup must create no VPC and register none. The manager still expects the
/// network when the source stack declares it, declares a `managed` cluster, the deployer
/// requests one in the advanced settings, or the stack has a cloud database or an extension type
/// that requires the network (`alien_core::keeps_cloud_network`). A resource behind an input
/// that gates a frozen resource counts only while that input is on, because the manager drops
/// such declined resources, live ones included, before it prepares the stack. A live resource
/// behind an input that gates nothing frozen is dropped only after, so it counts as ungated.
fn effective_gate(
    stack: &Stack,
    resource_id: &str,
    resource: &alien_core::ResourceEntry,
    target: TerraformTarget,
) -> Option<String> {
    if let Some(input_id) = &resource.enabled_when {
        return Some(input_id.clone());
    }
    if !target.is_kubernetes()
        || resource.config.resource_type() != Network::RESOURCE_TYPE
        || !alien_core::is_prepared_network(resource_id, resource)
    {
        return None;
    }
    // A cluster the preflight added mirrors the module's own mode, which is what this gate
    // follows; only a cluster the source stack declares fixes the answer.
    let declares_managed_cluster = stack.resources().any(|(id, entry)| {
        !alien_core::is_prepared_cluster(id, entry)
            && entry
                .config
                .downcast_ref::<alien_core::KubernetesCluster>()
                .is_some_and(|cluster| {
                    cluster.ownership == alien_core::KubernetesClusterOwnership::Managed
                })
    });
    if declares_managed_cluster {
        return None;
    }
    let frozen_gating: HashSet<&str> = alien_core::frozen_gated(stack)
        .map(|(_, input_id)| input_id)
        .collect();
    let mut network_gates = Vec::new();
    for (_, entry) in stack.resources() {
        if !alien_core::keeps_cloud_network(stack, entry) {
            continue;
        }
        match entry.enabled_when.as_deref() {
            Some(input_id) if frozen_gating.contains(input_id) => network_gates.push(input_id),
            _ => return None,
        }
    }
    Some(crate::emitters::enabled::kubernetes_network_gate(
        &network_gates,
    ))
}

/// Plan-time refusal of a database or cache that an existing cluster could not reach.
///
/// One module serves a created and an existing cluster and the deployer picks the mode at apply
/// time, so the build cannot always refuse. The module fails the plan instead, with the same
/// message the build gives (see `alien_core::existing_cluster_network_hosts`). A deployer who
/// brings a network (`network_mode = "use-existing"`) names the cluster's own, so that is theirs
/// to choose; a network fixed in the stack settings is likewise the deployer's.
fn existing_cluster_network_guard(
    stack: &Stack,
    stack_settings: &StackSettings,
    target: TerraformTarget,
    creates: &dyn Fn(&alien_core::ResourceEntry) -> bool,
) -> Option<Body> {
    if !target.is_kubernetes() {
        return None;
    }
    let cloud = target.cloud_platform();
    let network_mode_variable = match target {
        TerraformTarget::Eks => has_dynamic_aws_network_settings(stack_settings.network.as_ref()),
        TerraformTarget::Gke => has_dynamic_gcp_network_settings(stack_settings.network.as_ref()),
        _ => false,
    };
    if !network_mode_variable
        && matches!(
            stack_settings.network,
            Some(
                NetworkSettings::ByoVpcAws { .. }
                    | NetworkSettings::ByoVpcGcp { .. }
                    | NetworkSettings::ByoVnetAzure { .. }
            )
        )
    {
        return None;
    }
    let hint = network_mode_variable
        .then_some("set network_mode to use-existing and name the cluster's own network");
    let existing = if network_mode_variable {
        "var.kubernetes_cluster_mode == \"existing\" && var.network_mode != \"use-existing\""
    } else {
        "var.kubernetes_cluster_mode == \"existing\""
    };
    let preconditions: Vec<Structure> = stack
        .resources()
        .filter(|(_, entry)| {
            !alien_core::existing_cluster_network_hosts(entry, cloud) && creates(entry)
        })
        .map(|(id, entry)| {
            let accepted = match entry.enabled_when.as_deref() {
                None => "true".to_string(),
                Some(input) => format!("var.{}", stack_input_variable_name(input)),
            };
            nested(block(
                "precondition",
                [
                    attr(
                        "condition",
                        expr::raw(format!("!({existing} && {accepted})")),
                    ),
                    attr(
                        "error_message",
                        Expression::String(alien_core::existing_cluster_network_refusal(
                            entry.config.resource_type().as_ref(),
                            id,
                            hint,
                        )),
                    ),
                ],
            ))
        })
        .collect();
    if preconditions.is_empty() {
        return None;
    }
    Some(Body::from(vec![nested(resource_block(
        "terraform_data",
        "existing_cluster_network_guard",
        [nested(block("lifecycle", preconditions))],
    ))]))
}

/// Variable name for a stack input id. Shared with the gating helpers, which
/// only know the id.
pub(crate) fn stack_input_variable_name(input_id: &str) -> String {
    format!("input_{}", snake_case_identifier(input_id))
}

fn snake_case_identifier(value: &str) -> String {
    let mut output = String::new();
    let mut previous_was_separator = true;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            if ch.is_ascii_uppercase() && !previous_was_separator && !output.ends_with('_') {
                output.push('_');
            }
            output.push(ch.to_ascii_lowercase());
            previous_was_separator = false;
        } else if !output.ends_with('_') {
            output.push('_');
            previous_was_separator = true;
        }
    }
    let output = output.trim_matches('_').to_string();
    if output.is_empty() {
        "value".to_string()
    } else if output
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_digit())
    {
        format!("value_{output}")
    } else {
        output
    }
}

fn variables_body(
    target: TerraformTarget,
    network_vars: &NetworkVariables,
    stack_settings: &StackSettings,
    registration: Option<&TerraformRegistration>,
    helm_install: Option<&TerraformHelmInstall>,
    product_remote_operator: bool,
    deployment_name_default: &str,
    needs_azure_management_inputs: bool,
    needs_gcp_federation: bool,
    setup_only: bool,
    supported_aws_regions: &[String],
    stack_inputs: &[StackInputDefinition],
    needs_named_subnets: bool,
    needs_gateway_subnets: bool,
    selects_zones_for_machines: bool,
    profile: alien_core::SetupConfigurationProfile,
) -> Result<Body> {
    let mut blocks: Vec<Structure> = Vec::new();
    let advanced_settings_default = advanced_settings_default_json(target, stack_settings)?;

    blocks.push(nested(resource_prefix_variable_block()));

    blocks.push(nested(deployment_name_variable_block(
        registration
            .is_some()
            .then(|| deployment_name_default.to_string()),
    )));
    // A protected module registers through the deploy CLI after apply, which takes the token
    // and the endpoint itself; the module never holds them.
    if stack_settings.signing.is_none() {
        if crate::verified_setup::supported(target, stack_settings.setup_management, registration) {
            blocks.extend(
                crate::verified_setup::variables(target)
                    .into_iter()
                    .map(nested),
            );
        } else {
            // Only a module that registers itself reads the token. Without
            // registration the input stays declared so callers that pass it keep working.
            blocks.push(nested(variable_block(
            "token",
            if registration.is_none() {
                "Not used: this module does not register the deployment."
            } else if stack_settings.setup_management == alien_core::SetupManagement::Automatic {
                AUTOMATIC_TOKEN_DESCRIPTION
            } else {
                "Install token from the application setup page. This is the same token used by the deploy CLI --token flag."
            },
            registration.is_none().then(|| expr::raw("null")),
            true,
        )));
        }
        blocks.push(nested(management_url_variable_block(
            registration.is_some(),
            setup_only,
        )));
    }
    if !setup_only {
        blocks.push(nested(string_enum_variable_block(
            "deployment_model",
            "How runtime updates are delivered after setup.",
            deployment_model(stack_settings.deployment_model),
            &["push", "pull"],
        )));
        if profile == alien_core::SetupConfigurationProfile::Advanced {
            blocks.push(nested(variable_block(
            "advanced_settings_json",
            "Advanced JSON-encoded deployment settings. Most installations should use the typed variables in this module instead.",
            Some(Expression::String(advanced_settings_default)),
            true,
        )));
            blocks.push(nested(variable_block(
            "advanced_settings_overlay_json",
            "JSON-encoded deployment settings merged over the package defaults. Use this for partial advanced-setting overrides. Compute merges per pool and per container, so the ones it does not name keep their generated defaults.",
            Some(Expression::String("{}".to_string())),
            true,
        )));
        }
        blocks.push(nested(string_enum_variable_block(
            "endpoint_access",
            "Who can reach this deployment's endpoints. Private access requires AWS managed containers and cannot change after setup.",
            stack_settings.endpoint_access.as_str(),
            &["internet", "private"],
        )));
        if profile == alien_core::SetupConfigurationProfile::Advanced {
            blocks.push(nested(string_enum_variable_block(
                "updates_mode",
                "How application updates are delivered after setup.",
                updates_mode(stack_settings.updates),
                &["auto", "approval-required"],
            )));
            blocks.push(nested(string_enum_variable_block(
                "telemetry_mode",
                "How logs, metrics, and traces are collected.",
                telemetry_mode(stack_settings.telemetry),
                &["off", "auto", "approval-required"],
            )));
            blocks.push(nested(string_enum_variable_block(
                "heartbeats_mode",
                "Whether runtime health checks are enabled.",
                heartbeats_mode(stack_settings.heartbeats),
                &["off", "on"],
            )));
        }
    }

    if matches!(target.cloud_platform(), alien_core::Platform::Aws) {
        blocks.push(nested(aws_region_variable_block(supported_aws_regions)));
        if needs_gateway_subnets {
            for (name, description) in [
                (
                    "sandbox_subnet_ids",
                    "Dedicated sandbox connector subnets with only local routes, in at least two availability zones. Required with use-existing.",
                ),
                (
                    "sandbox_gateway_subnet_ids",
                    "Dedicated gateway subnets in at least two zones, with only local routes and the deployment NAT default route. Required with use-existing.",
                ),
            ] {
                blocks.push(nested(list_variable_block(name, description, Some(vec![]))));
            }
        }

        blocks.push(nested(variable_block(
            "managing_role_arn",
            "ARN of the management identity allowed to assume setup-created roles.",
            (!setup_only).then(|| Expression::String(String::new())),
            false,
        )));
        blocks.push(nested(management_external_id_variable_block()));
        if !setup_only {
            blocks.push(nested(variable_block(
                "managing_account_id",
                "AWS account ID that hosts application container images. Empty disables scoped cross-account image-pull grants.",
                Some(Expression::String(String::new())),
                false,
            )));
        }
    }
    if matches!(target.cloud_platform(), alien_core::Platform::Aws)
        && has_dynamic_aws_network_settings(stack_settings.network.as_ref())
    {
        blocks.push(nested(network_mode_variable_block(needs_named_subnets)));
        blocks.push(nested(variable_block(
            "vpc_cidr",
            "CIDR for a newly-created network. Empty uses 10.42.0.0/16.",
            Some(Expression::String(String::new())),
            false,
        )));
        blocks.push(nested(number_variable_block(
            "availability_zones",
            "Number of availability zones to use when creating a new network.",
            Some(2),
        )));
        if selects_zones_for_machines {
            blocks.push(nested(bool_variable_block(
                "select_zones_for_machines",
                "For new installs. When true, new subnets use only availability zones that offer \
                 every machine type the deployment names, and the plan fails when fewer than \
                 availability_zones zones do, also on an install created without it. Subnets that \
                 already exist never move. Needs ec2:DescribeInstanceTypeOfferings.",
                Some(false),
            )));
        }
        blocks.push(nested(variable_block(
            "vpc_id",
            "Existing VPC ID. Required when network is use-existing.",
            Some(Expression::String(String::new())),
            false,
        )));
        blocks.push(nested(list_variable_block(
            "public_subnet_ids",
            "Existing public subnet IDs. Required when network is use-existing.",
            Some(vec![]),
        )));
        blocks.push(nested(list_variable_block(
            "private_subnet_ids",
            "Existing private subnet IDs. Required when network is use-existing.",
            Some(vec![]),
        )));
        blocks.push(nested(list_variable_block(
            "security_group_ids",
            "Existing security group IDs. Required when network is use-existing.",
            Some(vec![]),
        )));
        blocks.push(nested(list_variable_block(
            "unsupported_availability_zone_ids",
            "Availability Zone IDs to exclude when selecting EKS control-plane subnets. \
             AWS publishes EKS-disallowed zones by ID, not by name, because AZ names are \
             account-local — the same physical zone can be `us-east-1e` in one account and \
             `us-east-1c` in another. The defaults cover the AZs AWS documents as not supporting \
             EKS control plane today (see \
             https://docs.aws.amazon.com/eks/latest/userguide/network-reqs.html); override per \
             region when AWS deprecates more.",
            Some(vec![
                // us-east-1e
                "use1-az3".to_string(),
                // us-west-1b
                "usw1-az2".to_string(),
                // ca-central-1d
                "cac1-az3".to_string(),
            ]),
        )));
    }
    if matches!(target.cloud_platform(), alien_core::Platform::Gcp) {
        blocks.push(nested(variable_block(
            "gcp_project",
            "GCP project ID.",
            None,
            false,
        )));
        blocks.push(nested(variable_block(
            "gcp_region",
            "GCP region.",
            Some(Expression::String("us-central1".to_string())),
            false,
        )));
        // Keep the reservation input on every GCP package as its setup contract marker.
        blocks.push(nested(variable_block(
            "deployment_id",
            "Immutable deployment ID reserved by the management service before setup.",
            (!needs_gcp_federation).then(|| Expression::String(String::new())),
            false,
        )));
        if needs_gcp_federation {
            for (name, description) in [
                (
                    "managing_oidc_issuer",
                    "OIDC issuer of the management identity.",
                ),
                (
                    "managing_oidc_subject",
                    "Exact immutable subject of the management identity.",
                ),
            ] {
                blocks.push(nested(variable_block(name, description, None, false)));
            }
        }
        blocks.push(nested(variable_block(
            "managing_service_account_email",
            "Management service account metadata; federation controls remote access.",
            Some(Expression::String(String::new())),
            false,
        )));
        let mut manage_roles = bool_variable_block(
            "gcp_manage_custom_roles",
            "Whether this module creates the GCP project custom roles it binds. Set to false when those roles are managed outside this stack.",
            Some(true),
        );
        let mut role_prefix = variable_block(
            "gcp_custom_role_prefix",
            "Prefix used for GCP project custom role IDs when gcp_manage_custom_roles is false. Empty uses resource_prefix.",
            Some(Expression::String(String::new())),
            false,
        );
        // Roles managed outside the module could grant management what only the verifier
        // may do, so a protected module creates its own.
        if stack_settings.signing.is_some() {
            manage_roles.body.0.push(nested(block(
                "validation",
                [
                    attr("condition", expr::raw("var.gcp_manage_custom_roles")),
                    attr(
                        "error_message",
                        Expression::String(
                            "A protected module creates its own custom roles.".to_string(),
                        ),
                    ),
                ],
            )));
            role_prefix.body.0.push(nested(block(
                "validation",
                [
                    attr("condition", expr::raw("var.gcp_custom_role_prefix == \"\"")),
                    attr(
                        "error_message",
                        Expression::String(
                            "A protected module names its custom roles after its own prefix."
                                .to_string(),
                        ),
                    ),
                ],
            )));
        }
        blocks.push(nested(manage_roles));
        blocks.push(nested(role_prefix));
        if has_dynamic_gcp_network_settings(stack_settings.network.as_ref()) {
            blocks.push(nested(variable_block(
                "network_mode",
                "Choose whether this setup creates a new network, uses an existing network, or uses the default network. Values: create-new, use-existing, use-default.",
                Some(Expression::String("create-new".to_string())),
                false,
            )));
            blocks.push(nested(variable_block(
                "network_cidr",
                "CIDR for a newly-created network. Empty uses 10.44.0.0/16.",
                Some(Expression::String(String::new())),
                false,
            )));
            blocks.push(nested(number_variable_block(
                "availability_zones",
                "Reserved for cross-cloud network-mode parity. GCP creates one regional subnet.",
                Some(2),
            )));
            blocks.push(nested(variable_block(
                "network_name",
                "Existing VPC network name. Required when network is use-existing.",
                Some(Expression::String(String::new())),
                false,
            )));
            blocks.push(nested(variable_block(
                "subnet_name",
                "Existing subnet name. Required when network is use-existing.",
                Some(Expression::String(String::new())),
                false,
            )));
            blocks.push(nested(variable_block(
                "network_region",
                "Existing subnet region. Empty uses gcp_region.",
                Some(Expression::String(String::new())),
                false,
            )));
        }
    }
    if matches!(target.cloud_platform(), alien_core::Platform::Azure) {
        blocks.push(nested(bool_variable_block(
            "azure_storage_import_existing_policy",
            "Import the existing account management policy when upgrading an older installation. Legacy container policy addresses are forgotten without deleting the remote policy. Leave false for a new account.",
            Some(false),
        )));
        blocks.push(nested(bool_variable_block(
            "azure_storage_live_lifecycle_enabled",
            "Explicitly activate lifecycle expiry for Live containers, including existing objects. Older packages ignored these declarations. Review all Live lifecycle rules before enabling; setup owns this shared account policy.",
            Some(false),
        )));
        blocks.push(nested(bool_variable_block(
            "azure_storage_lifecycle_enabled",
            "Enable declared Blob lifecycle rules. Set false and apply before retaining storage during uninstall.",
            Some(true),
        )));
        blocks.push(nested(variable_block(
            "azure_location",
            "Azure location.",
            Some(Expression::String("eastus".to_string())),
            false,
        )));
        blocks.push(nested(variable_block(
            "azure_subscription_id",
            "Azure subscription ID hosting the stack.",
            None,
            false,
        )));
        if target == TerraformTarget::Aks {
            blocks.push(nested(variable_block(
                "azure_tenant_id",
                "Azure tenant ID hosting the target AKS Kubernetes API identities.",
                None,
                false,
            )));
        }
        blocks.push(nested(variable_block(
            "azure_resource_group_name",
            "Azure resource group name.",
            None,
            false,
        )));
        if needs_azure_management_inputs {
            blocks.push(nested(variable_block(
                "azure_managing_tenant_id",
                "Azure tenant ID that hosts the management identity for cross-tenant access.",
                (!setup_only).then(|| Expression::String(String::new())),
                false,
            )));
            blocks.push(nested(variable_block(
                "azure_oidc_issuer",
                "OIDC issuer URL for Azure Federated Identity Credential.",
                (!setup_only).then(|| Expression::String(String::new())),
                false,
            )));
            blocks.push(nested(variable_block(
                "azure_oidc_subject",
                "OIDC subject claim for Azure Federated Identity Credential.",
                (!setup_only).then(|| Expression::String(String::new())),
                false,
            )));
        }
    }
    if target.is_kubernetes() {
        blocks.push(nested(variable_block(
            "kubernetes_cluster_mode",
            "Kubernetes cluster mode. Values: create or existing.",
            Some(Expression::String("create".to_string())),
            false,
        )));
        blocks.push(nested(variable_block(
            "kubernetes_namespace",
            "Kubernetes namespace for runtime resources.",
            Some(Expression::String("default".to_string())),
            false,
        )));
        if matches!(target, TerraformTarget::Eks) {
            let custom_domain_defaults =
                EksCustomDomainDefaults::from_settings(stack_settings.kubernetes.as_ref());
            blocks.push(nested(variable_block(
                "custom_domain_name",
                "Optional custom domain for public Kubernetes routes. Leave empty to use the generated load balancer hostname.",
                Some(Expression::String(
                    custom_domain_defaults.domain_name.unwrap_or_default(),
                )),
                false,
            )));
            blocks.push(nested(custom_domain_certificate_arn_variable_block(
                custom_domain_defaults.certificate_arn.unwrap_or_default(),
            )));
        }
    }
    if target.is_kubernetes() && installs_helm_chart(registration.is_some(), helm_install.is_some())
    {
        blocks.push(nested(bool_variable_block(
            "helm_install_enabled",
            "Whether this module installs the runtime Helm chart after registering the deployment.",
            Some(true),
        )));
        blocks.push(nested(variable_block(
            "helm_release_name",
            "Helm release name used for the runtime chart.",
            Some(Expression::String(
                helm_install.expect("checked above").release_name.clone(),
            )),
            false,
        )));
        blocks.push(nested(variable_block(
            "helm_chart",
            "OCI Helm chart reference to install.",
            Some(Expression::String(
                helm_install.expect("checked above").chart_ref.clone(),
            )),
            false,
        )));
        if product_remote_operator {
            blocks.push(nested(bool_variable_block(
                "remote_operator_enabled",
                "Whether to enable the embedded Remote Operator. Keep false until separate Remote Operator setup credentials are supplied.",
                Some(false),
            )));
            blocks.push(nested(bool_variable_block(
                "remote_operator_bootstrap_identity",
                "One-time acknowledgement for first enabling Remote Operator after the required disabled install. Set true for the first apply only, then immediately persist false.",
                Some(false),
            )));
            blocks.push(nested(non_negative_integer_variable_block(
                "remote_operator_sync_token_revision",
                "Monotonic credential revision. Increment this whenever remote_operator_sync_token changes so Terraform and the installed release retain the same rotation state.",
                0,
            )));
            blocks.push(nested(bool_variable_block(
                "kubernetes_namespace_create",
                "Whether Terraform creates and owns the Kubernetes namespace used by the Helm release. Keep false for default or any existing namespace.",
                Some(false),
            )));
            blocks.push(nested(optional_validated_sensitive_string_variable_block(
                "remote_operator_sync_token",
                "Distinct Remote Operator setup token. Never reuse the product deployment token.",
                "var.remote_operator_sync_token == null ? true : length(trimspace(var.remote_operator_sync_token)) > 0",
                "remote_operator_sync_token must be null or a non-empty token from a separate Remote Operator setup registration.",
            )));
            blocks.push(nested(optional_validated_sensitive_string_variable_block(
                "remote_operator_encryption_key",
                "Distinct 64-hex-character encryption key for the embedded Remote Operator.",
                "var.remote_operator_encryption_key == null || can(regex(\"^[0-9A-Fa-f]{64}$\", var.remote_operator_encryption_key))",
                "remote_operator_encryption_key must be null or exactly 64 hexadecimal characters.",
            )));
            blocks.push(nested(optional_validated_sensitive_string_variable_block(
                "remote_operator_collector_token",
                "Distinct log collector token from the same Remote Operator setup registration.",
                "var.remote_operator_collector_token == null ? true : length(trimspace(var.remote_operator_collector_token)) > 0",
                "remote_operator_collector_token must be null or a non-empty token from the Remote Operator setup registration.",
            )));
        }
    }
    if matches!(target, TerraformTarget::Eks) {
        blocks.push(nested(variable_block(
            "eks_cluster_name",
            "Existing EKS cluster name that Helm will install into.",
            Some(Expression::String(String::new())),
            false,
        )));
    }
    if matches!(target, TerraformTarget::Gke) {
        blocks.push(nested(variable_block(
            "gke_cluster_name",
            "Existing GKE cluster name that Helm will install into.",
            Some(Expression::String(String::new())),
            false,
        )));
        blocks.push(nested(variable_block(
            "gke_cluster_location",
            "Existing GKE cluster location (region or zone).",
            Some(Expression::String(String::new())),
            false,
        )));
    }
    if matches!(target, TerraformTarget::Aks) {
        blocks.push(nested(variable_block(
            "aks_cluster_name",
            "Existing AKS cluster name that Helm will install into.",
            Some(Expression::String(String::new())),
            false,
        )));
        blocks.push(nested(variable_block(
            "aks_cluster_resource_group_name",
            "Resource group containing the existing AKS cluster.",
            Some(Expression::String(String::new())),
            false,
        )));
    }

    for (name, description, default) in &network_vars.extra_string_vars {
        blocks.push(nested(variable_block(
            name,
            description,
            default.clone(),
            false,
        )));
    }
    for (name, description, default) in &network_vars.extra_list_vars {
        blocks.push(nested(list_variable_block(
            name,
            description,
            default.clone(),
        )));
    }
    for input in stack_inputs {
        blocks.push(nested(stack_input_variable_block(input)));
    }

    Ok(Body::from(blocks))
}

const DEPLOYMENT_NAME_MIN_LEN: usize = 2;
pub(crate) const DEPLOYMENT_NAME_MAX_LEN: usize = 100;
pub(crate) const RESOURCE_PREFIX_MAX_LEN: usize = 40;
/// Names with this prefix are reserved and rejected at registration.
const DEPLOYMENT_NAME_RESERVED_PREFIX: &str = "ag-";
/// Used when neither the display name nor the stack id yields a valid name.
const DEPLOYMENT_NAME_FALLBACK: &str = "deployment";

/// Whether `name` is accepted as a deployment name at registration: 2-100
/// lowercase letters and digits in groups joined by single hyphens, without
/// the reserved prefix. Mirrors the `name` variable's validation block.
fn is_valid_deployment_name(name: &str) -> bool {
    (DEPLOYMENT_NAME_MIN_LEN..=DEPLOYMENT_NAME_MAX_LEN).contains(&name.len())
        && !name.starts_with(DEPLOYMENT_NAME_RESERVED_PREFIX)
        && name.split('-').all(|group| {
            !group.is_empty()
                && group
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

/// Lowercases ASCII letters and digits and joins the groups between any other
/// characters with single hyphens, e.g. `"Acme Analytics"` -> `"acme-analytics"`.
fn slugify_deployment_name(value: &str) -> String {
    let mut slug = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    // The slug is ASCII, so truncating by bytes cannot split a character.
    slug.truncate(DEPLOYMENT_NAME_MAX_LEN);
    slug.trim_end_matches('-').to_string()
}

/// Default for the `name` variable of a self-registering module. The display
/// name is a human label ("Acme Analytics") while registration needs a
/// deployment name, so the default is the display name's slug, then the stack
/// id's slug.
fn default_deployment_name(display_name: Option<&str>, stack_id: &str) -> String {
    [display_name, Some(stack_id)]
        .into_iter()
        .flatten()
        .map(slugify_deployment_name)
        .find(|name| is_valid_deployment_name(name))
        .unwrap_or_else(|| DEPLOYMENT_NAME_FALLBACK.to_string())
}

/// The `name` variable is the deployment name sent at registration. Validating
/// it here fails `terraform plan` before any infrastructure is created, instead
/// of failing registration after apply.
fn deployment_name_variable_block(default: Option<String>) -> Block {
    let mut body = vec![
        attr("type", expr::raw("string")),
        attr(
            "description",
            Expression::String(
                "Deployment name, unique within the deployment group: 2-100 lowercase letters, numbers, and single hyphens. Shown in setup and cloud IAM review metadata."
                    .to_string(),
            ),
        ),
    ];
    if let Some(default) = default {
        body.push(attr("default", Expression::String(default)));
    }
    body.push(nested(block(
        "validation",
        [
            attr(
                "condition",
                expr::raw(format!(
                    "length(var.name) >= {DEPLOYMENT_NAME_MIN_LEN} && length(var.name) <= {DEPLOYMENT_NAME_MAX_LEN} && can(regex(\"^[a-z0-9]+(-[a-z0-9]+)*$\", var.name)) && !startswith(var.name, \"{DEPLOYMENT_NAME_RESERVED_PREFIX}\")"
                )),
            ),
            attr(
                "error_message",
                Expression::String(format!(
                    "name must be {DEPLOYMENT_NAME_MIN_LEN}-{DEPLOYMENT_NAME_MAX_LEN} characters of lowercase letters, numbers, and single hyphens; start and end with a letter or number; and not start with \"{DEPLOYMENT_NAME_RESERVED_PREFIX}\"."
                )),
            ),
        ],
    )));
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String("name".to_string())],
        body: Body::from(body),
    }
}

/// A self-registering module sends `management_url` to its provider resource, which
/// registers the deployment with that endpoint, so the variable is required there. Without
/// registration the value is only recorded for pull-style runtimes and stays optional.
fn management_url_variable_block(registered: bool, setup_only: bool) -> Block {
    if !registered {
        return variable_block(
            "management_url",
            if setup_only {
                "Management endpoint used to register this deployment."
            } else {
                "Optional management endpoint used by pull-style runtimes."
            },
            Some(Expression::String(String::new())),
            false,
        );
    }
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String("management_url".to_string())],
        body: Body::from(vec![
            attr("type", expr::raw("string")),
            attr(
                "description",
                Expression::String(
                    "Management endpoint this deployment registers with. The generated installation snippet supplies it."
                        .to_string(),
                ),
            ),
            nested(block(
                "validation",
                [
                    attr(
                        "condition",
                        expr::raw("can(regex(\"^https?://[^/?#]+\", var.management_url))"),
                    ),
                    attr(
                        "error_message",
                        Expression::String(
                            "management_url must be the http(s) management endpoint from the installation snippet."
                                .to_string(),
                        ),
                    ),
                ],
            )),
        ]),
    }
}

fn resource_prefix_variable_block() -> Block {
    let body = vec![
        attr("type", expr::raw("string")),
        attr(
            "description",
            Expression::String(
                "Optional stable physical resource prefix. Leave empty to generate one."
                    .to_string(),
            ),
        ),
        attr("default", Expression::String(String::new())),
        nested(block(
            "validation",
            [
                attr(
                    "condition",
                    expr::raw(format!(
                        "var.resource_prefix == \"\" || (can(regex(\"^[a-z][a-z0-9-]{{1,{}}}[a-z0-9]$\", var.resource_prefix)) && length(regexall(\"--\", var.resource_prefix)) == 0)",
                        RESOURCE_PREFIX_MAX_LEN - 2
                    )),
                ),
                attr(
                    "error_message",
                    Expression::String(format!(
                        "resource_prefix must be 3-{RESOURCE_PREFIX_MAX_LEN} characters: lowercase letters, numbers, and hyphens; start with a letter; end with a letter or number; and not contain consecutive hyphens."
                    )),
                ),
            ],
        )),
    ];
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String("resource_prefix".to_string())],
        body: Body::from(body),
    }
}

fn advanced_settings_default_json(
    target: TerraformTarget,
    stack_settings: &StackSettings,
) -> Result<String> {
    let mut value = serde_json::to_value(stack_settings)
        .into_alien_error()
        .map_err(|err| {
            AlienError::new(ErrorData::JsonSerializationFailed {
                reason: format!("failed to serialize StackSettings: {err}"),
            })
        })?;

    if let serde_json::Value::Object(ref mut object) = value {
        object.remove("deploymentModel");
        object.remove("updates");
        object.remove("telemetry");
        object.remove("heartbeats");
        object.remove("endpointAccess");
        // Setup writes the signing settings into the install and pins them in this module; a
        // later change to the registered settings changes neither, so they are not offered as one.
        object.remove("signing");
        if (matches!(target.cloud_platform(), alien_core::Platform::Aws)
            && has_dynamic_aws_network_settings(stack_settings.network.as_ref()))
            || (matches!(target.cloud_platform(), alien_core::Platform::Gcp)
                && has_dynamic_gcp_network_settings(stack_settings.network.as_ref()))
        {
            object.remove("network");
        }
        if target.is_kubernetes() {
            remove_kubernetes_exposure_default(object);
        }
    }

    serde_json::to_string(&sort_json_object_keys(value))
        .into_alien_error()
        .map_err(|err| {
            AlienError::new(ErrorData::JsonSerializationFailed {
                reason: format!("failed to serialize advanced settings default: {err}"),
            })
        })
}

fn sort_json_object_keys(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .into_iter()
                .map(sort_json_object_keys)
                .collect::<Vec<_>>(),
        ),
        serde_json::Value::Object(map) => {
            let mut entries = map.into_iter().collect::<Vec<_>>();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));

            let mut sorted = serde_json::Map::new();
            for (key, value) in entries {
                sorted.insert(key, sort_json_object_keys(value));
            }
            serde_json::Value::Object(sorted)
        }
        value => value,
    }
}

fn remove_kubernetes_exposure_default(object: &mut serde_json::Map<String, serde_json::Value>) {
    let Some(serde_json::Value::Object(kubernetes)) = object.get_mut("kubernetes") else {
        return;
    };
    kubernetes.remove("exposure");
    if kubernetes.is_empty() {
        object.remove("kubernetes");
    }
}

#[derive(Default)]
struct EksCustomDomainDefaults {
    domain_name: Option<String>,
    certificate_arn: Option<String>,
}

impl EksCustomDomainDefaults {
    fn from_settings(settings: Option<&KubernetesSettings>) -> Self {
        let Some(KubernetesSettings {
            exposure:
                Some(KubernetesExposureSettings::Custom {
                    domain,
                    certificate,
                    ..
                }),
            ..
        }) = settings
        else {
            return Self::default();
        };

        Self {
            domain_name: Some(domain.clone()),
            certificate_arn: match certificate {
                KubernetesCertificateMode::AwsAcmArn { certificate_arn } => {
                    Some(certificate_arn.clone())
                }
                _ => None,
            },
        }
    }
}

fn aws_region_variable_block(supported_aws_regions: &[String]) -> Block {
    let default_region = supported_aws_regions
        .first()
        .cloned()
        .unwrap_or_else(|| "us-east-1".to_string());
    let mut body: Vec<Structure> = vec![
        attr("type", expr::raw("string")),
        attr(
            "description",
            Expression::String("AWS region used by the AWS provider.".to_string()),
        ),
        attr("default", Expression::String(default_region)),
    ];

    if !supported_aws_regions.is_empty() {
        let supported = Expression::Array(
            supported_aws_regions
                .iter()
                .cloned()
                .map(Expression::String)
                .collect(),
        );
        let regions = supported_aws_regions.join(", ");
        body.push(nested(block(
            "validation",
            [
                attr(
                    "condition",
                    Expression::FuncCall(Box::new(
                        hcl::expr::FuncCall::builder(Identifier::sanitized("contains"))
                            .arg(supported)
                            .arg(expr::raw("var.aws_region"))
                            .build(),
                    )),
                ),
                attr(
                    "error_message",
                    Expression::String(format!(
                        "aws_region must be one of the AWS regions supported by this environment: {regions}."
                    )),
                ),
            ],
        )));
    }

    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String("aws_region".to_string())],
        body: Body::from(body),
    }
}

fn list_variable_block(name: &str, description: &str, default: Option<Vec<String>>) -> Block {
    let mut body: Vec<Structure> = vec![
        attr("type", expr::raw("list(string)")),
        attr("description", Expression::String(description.to_string())),
    ];
    if let Some(default) = default {
        body.push(attr(
            "default",
            Expression::Array(default.into_iter().map(Expression::String).collect()),
        ));
    }
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String(name.to_string())],
        body: Body::from(body),
    }
}

fn number_variable_block(name: &str, description: &str, default: Option<i64>) -> Block {
    let mut body: Vec<Structure> = vec![
        attr("type", expr::raw("number")),
        attr("description", Expression::String(description.to_string())),
    ];
    if let Some(default) = default {
        body.push(attr(
            "default",
            Expression::Number(hcl::Number::from(default)),
        ));
    }
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String(name.to_string())],
        body: Body::from(body),
    }
}

fn non_negative_integer_variable_block(name: &str, description: &str, default: i64) -> Block {
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String(name.to_string())],
        body: Body::from(vec![
            attr("type", expr::raw("number")),
            attr("description", Expression::String(description.to_string())),
            attr("default", Expression::Number(hcl::Number::from(default))),
            nested(block(
                "validation",
                [
                    attr(
                        "condition",
                        expr::raw(format!(
                            "var.{name} >= 0 && floor(var.{name}) == var.{name}"
                        )),
                    ),
                    attr(
                        "error_message",
                        Expression::String(format!("{name} must be a non-negative integer.")),
                    ),
                ],
            )),
        ]),
    }
}

fn bool_variable_block(name: &str, description: &str, default: Option<bool>) -> Block {
    let mut body: Vec<Structure> = vec![
        attr("type", expr::raw("bool")),
        attr("description", Expression::String(description.to_string())),
    ];
    if let Some(default) = default {
        body.push(attr("default", Expression::Bool(default)));
    }
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String(name.to_string())],
        body: Body::from(body),
    }
}

fn string_enum_variable_block(
    name: &str,
    description: &str,
    default: &str,
    allowed_values: &[&str],
) -> Block {
    let allowed = Expression::Array(
        allowed_values
            .iter()
            .map(|value| Expression::String((*value).to_string()))
            .collect(),
    );
    let allowed_text = allowed_values.join(", ");
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String(name.to_string())],
        body: Body::from(vec![
            attr("type", expr::raw("string")),
            attr("description", Expression::String(description.to_string())),
            attr("default", Expression::String(default.to_string())),
            nested(block(
                "validation",
                [
                    attr(
                        "condition",
                        Expression::FuncCall(Box::new(
                            hcl::expr::FuncCall::builder(Identifier::sanitized("contains"))
                                .arg(allowed)
                                .arg(expr::raw(format!("var.{name}")))
                                .build(),
                        )),
                    ),
                    attr(
                        "error_message",
                        Expression::String(format!("{name} must be one of: {allowed_text}.")),
                    ),
                ],
            )),
        ]),
    }
}

/// The `network_mode` description, which is also where the withheld value is explained.
///
/// A restricted sandbox routes session egress through a VPC connector that must name subnets, and
/// the account default VPC's cannot be enumerated at setup.
/// Whether `network_mode` withholds `use-default`, so setup always names subnets: a restricted
/// sandbox's connector needs them, and on AWS so does a protected stack's verifier, which launches
/// machines only into subnets setup fixes (setup can't name the account default VPC's). On GCP
/// setup names the default network's subnet, so the default stays offered there.
fn network_mode_names_subnets(stack: &Stack, target: TerraformTarget) -> bool {
    alien_core::restricts_network_mode(stack, target.is_kubernetes())
        || (target == TerraformTarget::Aws && alien_core::verifier_launches_machines(stack))
}

fn network_mode_description(needs_named_subnets: bool) -> &'static str {
    if needs_named_subnets {
        "Choose whether this setup creates a new network or uses an existing one. Values: create-new, use-existing. This application's private resources require explicit subnet IDs, which setup cannot discover from the account default VPC."
    } else {
        "Choose whether this setup creates a new network, uses an existing network, or uses the default network. Values: create-new, use-existing, use-default."
    }
}

/// The `network_mode` variable, refusing the withheld mode at `terraform plan`.
///
/// CloudFormation withholds it from `AllowedValues`, where the console refuses it before anything
/// is created. Without the same gate here the module plans cleanly and then fails at AWS on the
/// connector, leaving the installer with a half-built stack.
///
/// The validation sits on this variable rather than a guard of its own: referencing another
/// variable inside `validation` needs Terraform 1.9, and these modules declare 1.5.
fn network_mode_variable_block(needs_named_subnets: bool) -> Block {
    let mut body: Vec<Structure> = vec![
        attr("type", expr::raw("string")),
        attr(
            "description",
            Expression::String(network_mode_description(needs_named_subnets).to_string()),
        ),
        attr("default", Expression::String("create-new".to_string())),
    ];

    if needs_named_subnets {
        body.push(Structure::Block(Block {
            identifier: Identifier::sanitized("validation"),
            labels: vec![],
            body: Body::from(vec![
                attr(
                    "condition",
                    expr::raw("contains([\"create-new\", \"use-existing\"], var.network_mode)"),
                ),
                attr(
                    "error_message",
                    Expression::String(
                        "network_mode must be create-new or use-existing: this application's private resources must name subnets."
                            .to_string(),
                    ),
                ),
            ]),
        }));
    }

    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String("network_mode".to_string())],
        body: Body::from(body),
    }
}

/// `management_external_id`: the ExternalId the management roles require.
/// Empty keeps the trust modules had before the variable existed.
fn management_external_id_variable_block() -> Block {
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String("management_external_id".to_string())],
        body: Body::from(vec![
            attr("type", expr::raw("string")),
            attr(
                "description",
                Expression::String(
                    "ExternalId from the setup page. The management roles require it on every AssumeRole, so only this installation's control plane can use them. Leave it empty only to update a module applied before this variable existed."
                        .to_string(),
                ),
            ),
            attr("default", Expression::String(String::new())),
            attr("sensitive", Expression::Bool(true)),
            nested(block(
                "validation",
                [
                    attr(
                        "condition",
                        expr::raw(format!(
                            r#"var.management_external_id == "" || can(regex("{}", var.management_external_id))"#,
                            alien_core::MANAGEMENT_EXTERNAL_ID_PARAMETER_PATTERN
                                .trim_start_matches("^$|")
                        )),
                    ),
                    attr(
                        "error_message",
                        Expression::String(
                            "management_external_id must be the ExternalId shown on the setup page: 32 to 128 letters and digits."
                                .to_string(),
                        ),
                    ),
                ]),
            ),
        ]),
    }
}

fn variable_block(
    name: &str,
    description: &str,
    default: Option<Expression>,
    sensitive: bool,
) -> Block {
    let mut body: Vec<Structure> = vec![
        attr("type", expr::raw("string")),
        attr("description", Expression::String(description.to_string())),
    ];
    if let Some(default) = default {
        body.push(attr("default", default));
    }
    if sensitive {
        body.push(attr("sensitive", Expression::Bool(true)));
    }
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String(name.to_string())],
        body: Body::from(body),
    }
}

fn optional_validated_sensitive_string_variable_block(
    name: &str,
    description: &str,
    condition: &str,
    error_message: &str,
) -> Block {
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String(name.to_string())],
        body: Body::from(vec![
            attr("type", expr::raw("string")),
            attr("description", Expression::String(description.to_string())),
            attr("default", expr::raw("null")),
            attr("sensitive", Expression::Bool(true)),
            nested(block(
                "validation",
                [
                    attr("condition", expr::raw(condition)),
                    attr(
                        "error_message",
                        Expression::String(error_message.to_string()),
                    ),
                ],
            )),
        ]),
    }
}

fn stack_input_variable_block(input: &StackInputDefinition) -> Block {
    let variable_name = terraform_stack_input_variable_name(input);
    let mut body: Vec<Structure> = vec![
        attr(
            "type",
            if input.when.is_some() {
                expr::raw("any")
            } else {
                stack_input_terraform_type(input)
            },
        ),
        attr(
            "description",
            // The label is a heading, not a sentence, so give it a stop of its
            // own — a customer reads these two joined in `variables.tf`.
            Expression::String(stack_input_description(&input.label, &input.description)),
        ),
    ];
    if let Some(default) = input.default.as_ref().map(stack_input_default_expression) {
        body.push(attr("default", default));
    } else if !input.required || input.when.is_some() {
        body.push(attr("default", expr::raw("null")));
        body.push(attr("nullable", Expression::Bool(true)));
    }
    if input.kind == StackInputKind::Secret {
        body.push(attr("sensitive", Expression::Bool(true)));
    }
    let mut conditions = stack_input_validation_conditions(input, &variable_name);
    if let Some(when) = &input.when {
        let active = format!(
            "var.{} == {}",
            stack_input_variable_name(&when.input),
            when.equals
        );
        let variable = format!("var.{variable_name}");
        let valid_type = match input.kind {
            StackInputKind::String | StackInputKind::Secret | StackInputKind::Enum => {
                format!("can(tostring({variable})) && jsonencode({variable}) == jsonencode(tostring({variable}))")
            }
            StackInputKind::Number | StackInputKind::Integer => {
                format!("can(tonumber({variable})) && jsonencode({variable}) == jsonencode(tonumber({variable}))")
            }
            StackInputKind::Boolean => format!("can(tobool({variable})) && jsonencode({variable}) == jsonencode(tobool({variable}))"),
            StackInputKind::StringList => format!("can(tolist({variable})) && alltrue([for item in tolist({variable}) : item != null && jsonencode(item) == jsonencode(tostring(item))])"),
        };
        conditions.push(valid_type);
        conditions = conditions
            .into_iter()
            .map(|condition| {
                format!("{active} ? (var.{variable_name} == null ? true : try(({condition}), false)) : true")
            })
            .collect();
        if input.required {
            let present = match input.kind {
                StackInputKind::String
                | StackInputKind::Secret
                | StackInputKind::Enum
                | StackInputKind::StringList => {
                    format!("var.{variable_name} == null ? false : length(var.{variable_name}) > 0")
                }
                _ => format!("var.{variable_name} != null"),
            };
            conditions.push(format!("{active} ? ({present}) : true"));
        }
    }
    for condition in conditions {
        body.push(nested(block(
            "validation",
            [
                attr("condition", expr::raw(condition)),
                attr(
                    "error_message",
                    Expression::String(stack_input_validation_message(input)),
                ),
            ],
        )));
    }
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String(variable_name)],
        body: Body::from(body),
    }
}

fn stack_input_terraform_type(input: &StackInputDefinition) -> Expression {
    match input.kind {
        StackInputKind::Number | StackInputKind::Integer => expr::raw("number"),
        StackInputKind::Boolean => expr::raw("bool"),
        StackInputKind::StringList => expr::raw("list(string)"),
        StackInputKind::String | StackInputKind::Secret | StackInputKind::Enum => {
            expr::raw("string")
        }
    }
}

fn stack_input_default_expression(default: &StackInputDefaultValue) -> Expression {
    match default {
        StackInputDefaultValue::String(value) => Expression::String(value.clone()),
        StackInputDefaultValue::Number(value) => expr::raw(value),
        StackInputDefaultValue::Boolean(value) => Expression::Bool(*value),
        StackInputDefaultValue::StringList(values) => {
            Expression::Array(values.iter().cloned().map(Expression::String).collect())
        }
    }
}

fn stack_input_validation_conditions(
    input: &StackInputDefinition,
    variable_name: &str,
) -> Vec<String> {
    let mut conditions = Vec::new();
    let variable = format!("var.{variable_name}");
    let optional_prefix = (!input.required && input.default.is_none())
        .then(|| format!("{variable} == null ? true : "))
        .unwrap_or_default();

    if input.kind == StackInputKind::Integer {
        conditions.push(format!("{optional_prefix}floor({variable}) == {variable}"));
    }

    if let Some(validation) = &input.validation {
        add_stack_input_validation_conditions(
            validation,
            input,
            &variable,
            &optional_prefix,
            &mut conditions,
        );
    }

    conditions
}

fn add_stack_input_validation_conditions(
    validation: &StackInputValidation,
    input: &StackInputDefinition,
    variable: &str,
    optional_prefix: &str,
    conditions: &mut Vec<String>,
) {
    if let Some(values) = &validation.values {
        let allowed = hcl_string_array(values);
        conditions.push(format!("{optional_prefix}contains({allowed}, {variable})"));
    }
    if let Some(pattern) = &validation.pattern {
        let whole_pattern = format!("^(?:{pattern})$");
        conditions.push(format!(
            "{optional_prefix}can(regex({}, {variable}))",
            hcl_string(&whole_pattern)
        ));
    }
    if matches!(
        input.kind,
        StackInputKind::String | StackInputKind::Secret | StackInputKind::Enum
    ) {
        if let Some(min) = validation.min_length {
            conditions.push(format!("{optional_prefix}length({variable}) >= {min}"));
        }
        if let Some(max) = validation.max_length {
            conditions.push(format!("{optional_prefix}length({variable}) <= {max}"));
        }
    }
    if matches!(input.kind, StackInputKind::Number | StackInputKind::Integer) {
        if let Some(min) = &validation.min {
            conditions.push(format!("{optional_prefix}{variable} >= {min}"));
        }
        if let Some(max) = &validation.max {
            conditions.push(format!("{optional_prefix}{variable} <= {max}"));
        }
    }
    if input.kind == StackInputKind::StringList {
        if let Some(min) = validation.min_items {
            conditions.push(format!("{optional_prefix}length({variable}) >= {min}"));
        }
        if let Some(max) = validation.max_items {
            conditions.push(format!("{optional_prefix}length({variable}) <= {max}"));
        }
    }
}

fn stack_input_validation_message(input: &StackInputDefinition) -> String {
    format!("{} is invalid. {}", input.label, input.description)
}

fn hcl_string(value: &str) -> String {
    serde_json::to_string(value).expect("serializing string literal should not fail")
}

fn hcl_string_array(values: &[String]) -> String {
    format!(
        "[{}]",
        values
            .iter()
            .map(|value| hcl_string(value))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn custom_domain_certificate_arn_variable_block(default: String) -> Block {
    Block {
        identifier: Identifier::sanitized("variable"),
        labels: vec![BlockLabel::String(
            "custom_domain_certificate_arn".to_string(),
        )],
        body: Body::from(vec![
            attr("type", expr::raw("string")),
            attr(
                "description",
                Expression::String(
                    "ACM certificate ARN for custom_domain_name. Required when custom_domain_name is set."
                        .to_string(),
                ),
            ),
            attr("default", Expression::String(default)),
            nested(block(
                "validation",
                [
                    attr(
                        "condition",
                        expr::raw(
                            r#"var.custom_domain_certificate_arn == "" ? var.custom_domain_name == "" : can(regex("^arn:aws(-[a-z]+)?:acm:[a-z0-9-]+:[0-9]{12}:certificate/.+$", var.custom_domain_certificate_arn))"#,
                        ),
                    ),
                    attr(
                        "error_message",
                        Expression::String(
                            "custom_domain_certificate_arn must be a valid AWS ACM certificate ARN when custom_domain_name is set."
                                .to_string(),
                        ),
                    ),
                ],
            )),
        ]),
    }
}

fn providers_body(
    target: TerraformTarget,
    registration: Option<&TerraformRegistration>,
    include_kubernetes_provider: bool,
    include_helm_provider: bool,
    include_azapi_provider: bool,
    include_awscc_provider: bool,
    include_google_beta_provider: bool,
) -> Body {
    let mut structures: Vec<Structure> = Vec::new();
    match target.cloud_platform() {
        alien_core::Platform::Aws => {
            structures.push(Structure::Block(Block {
                identifier: Identifier::sanitized("provider"),
                labels: vec![BlockLabel::String("aws".to_string())],
                body: Body::from(vec![attr("region", expr::raw("var.aws_region"))]),
            }));
            structures.push(Structure::Block(Block {
                identifier: Identifier::sanitized("data"),
                labels: vec![
                    BlockLabel::String("aws_caller_identity".to_string()),
                    BlockLabel::String("current".to_string()),
                ],
                body: Body::default(),
            }));
            structures.push(Structure::Block(Block {
                identifier: Identifier::sanitized("data"),
                labels: vec![
                    BlockLabel::String("aws_region".to_string()),
                    BlockLabel::String("current".to_string()),
                ],
                body: Body::default(),
            }));
            structures.push(Structure::Block(Block {
                identifier: Identifier::sanitized("data"),
                labels: vec![
                    BlockLabel::String("aws_partition".to_string()),
                    BlockLabel::String("current".to_string()),
                ],
                body: Body::default(),
            }));
            // awscc has no ambient default: declaring it in required_providers without a
            // provider block makes `terraform plan` refuse the module outright. It also has to
            // name the same region as the `aws` provider, or the image is built somewhere the
            // binding will not look for it.
            if include_awscc_provider {
                structures.push(Structure::Block(Block {
                    identifier: Identifier::sanitized("provider"),
                    labels: vec![BlockLabel::String("awscc".to_string())],
                    body: Body::from(vec![attr("region", expr::raw("var.aws_region"))]),
                }));
            }
        }
        alien_core::Platform::Gcp => {
            structures.push(Structure::Block(Block {
                identifier: Identifier::sanitized("provider"),
                labels: vec![BlockLabel::String("google".to_string())],
                body: Body::from(vec![
                    attr("project", expr::raw("var.gcp_project")),
                    attr("region", expr::raw("var.gcp_region")),
                ]),
            }));
            // Declared in required_providers without a provider block, google-beta has no
            // project or credentials to work from and plan refuses the module.
            if include_google_beta_provider {
                structures.push(Structure::Block(Block {
                    identifier: Identifier::sanitized("provider"),
                    labels: vec![BlockLabel::String("google-beta".to_string())],
                    body: Body::from(vec![
                        attr("project", expr::raw("var.gcp_project")),
                        attr("region", expr::raw("var.gcp_region")),
                    ]),
                }));
            }
        }
        alien_core::Platform::Azure => {
            structures.push(Structure::Block(Block {
                identifier: Identifier::sanitized("provider"),
                labels: vec![BlockLabel::String("azurerm".to_string())],
                body: Body::from(vec![
                    attr(
                        "resource_provider_registrations",
                        Expression::String("none".to_string()),
                    ),
                    // Track accepted creates before polling so failures remain
                    // available to Terraform cleanup. Keep group deletion guarded:
                    // retained key vaults are deliberately detached from state.
                    nested(block(
                        "features",
                        [
                            attr(
                                "persist_id_on_create_before_polling_for_completion",
                                Expression::Bool(true),
                            ),
                            nested(block(
                                "resource_group",
                                [attr(
                                    "prevent_deletion_if_contains_resources",
                                    Expression::Bool(true),
                                )],
                            )),
                        ],
                    )),
                ]),
            }));
            if include_azapi_provider {
                structures.push(Structure::Block(Block {
                    identifier: Identifier::sanitized("provider"),
                    labels: vec![BlockLabel::String("azapi".to_string())],
                    body: Body::default(),
                }));
            }
        }
        _ => {}
    }
    if include_kubernetes_provider {
        structures.push(Structure::Block(Block {
            identifier: Identifier::sanitized("provider"),
            labels: vec![BlockLabel::String("kubernetes".to_string())],
            body: Body::from(kubernetes_provider_body(target, false)),
        }));
    }
    if include_helm_provider {
        structures.push(Structure::Block(Block {
            identifier: Identifier::sanitized("provider"),
            labels: vec![BlockLabel::String("helm".to_string())],
            body: Body::from(vec![attr(
                "kubernetes",
                provider_config_object(kubernetes_provider_body(target, true)),
            )]),
        }));
    }
    if let Some(registration) = registration {
        // Terraform keeps resource arguments in state but never provider
        // configuration, so the install token is given to the provider.
        structures.push(Structure::Block(Block {
            identifier: Identifier::sanitized("provider"),
            labels: vec![BlockLabel::String(registration.provider_name.clone())],
            body: Body::from(vec![attr("token", expr::raw("var.token"))]),
        }));
    }
    Body::from(structures)
}

fn provider_config_object(items: Vec<Structure>) -> Expression {
    expr::object(items.into_iter().filter_map(|item| {
        let Structure::Attribute(attribute) = item else {
            return None;
        };
        Some((attribute.key.to_string(), attribute.expr))
    }))
}

fn kubernetes_provider_body(target: TerraformTarget, for_helm: bool) -> Vec<Structure> {
    match target {
        // EKS: use the `exec` auth plugin instead of
        // `data.aws_eks_cluster_auth.target.token` because that data source
        // resolves the token at *plan* time. The token's lifetime is ~15
        // minutes; a multi-step apply (cluster creation, IAM provisioning,
        // then Helm install) routinely exceeds that and surfaces as "the
        // server has asked for the client to provide credentials" mid-apply.
        // `exec` regenerates the token per Kubernetes API call. The
        // generated `kubernetes_kubeconfig` local already uses this pattern
        // for the `kubectl` CLI output; mirroring it here keeps both paths
        // honoring the same auth flow.
        TerraformTarget::Eks => {
            let exec = vec![
                attr(
                    "api_version",
                    Expression::String("client.authentication.k8s.io/v1beta1".to_string()),
                ),
                attr("command", Expression::String("aws".to_string())),
                attr(
                    "args",
                    expr::raw(
                        "[\"eks\", \"get-token\", \"--cluster-name\", data.aws_eks_cluster.target.name, \"--region\", var.aws_region]",
                    ),
                ),
            ];
            let exec = if for_helm {
                // Helm 3 configures Kubernetes through an object attribute.
                attr("exec", provider_config_object(exec))
            } else {
                // The Kubernetes provider requires a nested exec block.
                nested(block("exec", exec))
            };
            vec![
                attr("host", expr::raw("data.aws_eks_cluster.target.endpoint")),
                attr(
                    "cluster_ca_certificate",
                    expr::raw(
                        "base64decode(data.aws_eks_cluster.target.certificate_authority[0].data)",
                    ),
                ),
                exec,
            ]
        }
        TerraformTarget::Gke => vec![
            attr(
                "host",
                expr::raw("\"https://${data.google_container_cluster.target.endpoint}\""),
            ),
            attr(
                "cluster_ca_certificate",
                expr::raw(
                    "base64decode(data.google_container_cluster.target.master_auth[0].cluster_ca_certificate)",
                ),
            ),
            attr(
                "token",
                expr::raw("data.google_client_config.current.access_token"),
            ),
        ],
        TerraformTarget::Aks => vec![
            attr(
                "host",
                expr::raw("data.azurerm_kubernetes_cluster.target.kube_config[0].host"),
            ),
            attr(
                "cluster_ca_certificate",
                expr::raw(
                    "base64decode(data.azurerm_kubernetes_cluster.target.kube_config[0].cluster_ca_certificate)",
                ),
            ),
            attr(
                "client_certificate",
                expr::raw(
                    "base64decode(data.azurerm_kubernetes_cluster.target.kube_config[0].client_certificate)",
                ),
            ),
            attr(
                "client_key",
                expr::raw(
                    "base64decode(data.azurerm_kubernetes_cluster.target.kube_config[0].client_key)",
                ),
            ),
        ],
        _ => Vec::new(),
    }
}

fn resource_prefix_body() -> Body {
    Body::from(vec![Structure::Block(resource_block(
        "random_id",
        "resource_prefix",
        [attr(
            "byte_length",
            Expression::Number(hcl::Number::from(4)),
        )],
    ))])
}

fn locals_body(
    target: TerraformTarget,
    stack_settings: &StackSettings,
    registration_resources: Vec<(Option<String>, Expression)>,
    extra: &IndexMap<String, Expression>,
    has_remote_management: bool,
    setup_only: bool,
    profile: alien_core::SetupConfigurationProfile,
    conditional_network_setting: Option<&(String, String)>,
    kubernetes_network_gate: Option<Option<&str>>,
    gke_cluster_network: bool,
) -> Result<Body> {
    let mut body: Vec<Structure> = Vec::new();

    body.push(attr(
        "resource_prefix",
        expr::raw(
            "var.resource_prefix == \"\" ? format(\"a%s\", random_id.resource_prefix.hex) : var.resource_prefix",
        ),
    ));
    body.push(attr("deployment_name", expr::raw("var.name")));
    if matches!(target.cloud_platform(), alien_core::Platform::Gcp) {
        body.push(attr(
            "gcp_custom_role_prefix",
            expr::raw(
                "var.gcp_custom_role_prefix != \"\" ? substr(replace(lower(var.gcp_custom_role_prefix), \"-\", \"_\"), 0, 18) : length(replace(lower(local.resource_prefix), \"-\", \"_\")) <= 18 ? replace(lower(local.resource_prefix), \"-\", \"_\") : format(\"%s_%s\", substr(replace(lower(local.resource_prefix), \"-\", \"_\"), 0, 9), substr(sha256(local.resource_prefix), 0, 8))",
            ),
        ));
    }
    body.push(attr(
        "deployment_platform",
        Expression::String(target.deployment_platform().as_str().to_string()),
    ));
    if let Some(base_platform) = target.base_platform() {
        body.push(attr(
            "deployment_base_platform",
            Expression::String(base_platform.as_str().to_string()),
        ));
    }
    body.push(attr(
        "deployment_target",
        Expression::String(target.name().to_string()),
    ));
    body.push(attr("deployment_region", region_expression(target)));
    body.push(attr(
        "deployment_management_config",
        if has_remote_management {
            management_config_expression(target, setup_only)
        } else {
            expr::raw("null")
        },
    ));
    if !setup_only {
        let advanced_settings = if profile == alien_core::SetupConfigurationProfile::Advanced {
            body.extend([
                attr(
                    "advanced_settings_defaults",
                    expr::raw("jsondecode(var.advanced_settings_json)"),
                ),
                attr(
                    "advanced_settings_overlay",
                    expr::raw("jsondecode(var.advanced_settings_overlay_json)"),
                ),
            ]);
            // `merge` is top-level only. Compute merges per pool and per container, so an overlay
            // written before a release added a pool keeps that pool's default; an entry the
            // overlay names wins whole, because a fixed pool and a range have different fields.
            expr::raw(
                r#"merge(local.advanced_settings_defaults, local.advanced_settings_overlay, jsondecode(
    try(local.advanced_settings_overlay.compute, null) == null ? "{}" : jsonencode({
      compute = merge(
        try(local.advanced_settings_defaults.compute, {}),
        local.advanced_settings_overlay.compute,
        { for key in ["containers", "pools"] : key => merge(try(local.advanced_settings_defaults.compute[key], {}), local.advanced_settings_overlay.compute[key]) if can(keys(local.advanced_settings_overlay.compute[key])) },
      )
    })
  ))"#,
            )
        } else {
            body.extend([
                attr(
                    "updates_mode",
                    Expression::String(updates_mode(stack_settings.updates).to_string()),
                ),
                attr(
                    "telemetry_mode",
                    Expression::String(telemetry_mode(stack_settings.telemetry).to_string()),
                ),
                attr(
                    "heartbeats_mode",
                    Expression::String(heartbeats_mode(stack_settings.heartbeats).to_string()),
                ),
            ]);
            Expression::FuncCall(Box::new(
                hcl::expr::FuncCall::builder(hcl::Identifier::sanitized("jsondecode"))
                    .arg(Expression::String(advanced_settings_default_json(
                        target,
                        stack_settings,
                    )?))
                    .build(),
            ))
        };
        body.push(attr("advanced_settings", advanced_settings));
    }
    if target.is_kubernetes() {
        // The settings above send `network` only through `local.advanced_settings`, so a network
        // the deployer asked for there is exactly what the network gate must follow.
        body.push(attr(
            crate::emitters::enabled::ADVANCED_NETWORK_LOCAL,
            if setup_only {
                expr::raw("false")
            } else {
                // The advanced settings variables are sensitive, and the gate feeds resource
                // counts and non-sensitive outputs, so it drops the mark (a plain value cannot
                // be passed to nonsensitive() directly).
                expr::raw(
                    "nonsensitive(sensitive(try(local.advanced_settings.network, null) != null))",
                )
            },
        ));
    }
    if target.is_kubernetes() {
        let generated_kubernetes_exposure = extra
            .get("kubernetes_exposure")
            .cloned()
            .unwrap_or_else(|| {
                expr::object([("mode", Expression::String("disabled".to_string()))])
            });
        if matches!(target, TerraformTarget::Eks) {
            body.push(attr(
                "generated_kubernetes_exposure",
                generated_kubernetes_exposure,
            ));
            body.push(attr(
                "kubernetes_exposure",
                expr::raw(
                    r#"jsondecode(var.custom_domain_name == "" ? jsonencode(local.generated_kubernetes_exposure) : jsonencode(merge(local.generated_kubernetes_exposure, {
  mode   = "custom"
  domain = var.custom_domain_name
  certificate = {
    mode           = "awsAcmArn"
    certificateArn = var.custom_domain_certificate_arn
  }
})))"#,
                ),
            ));
        } else {
            body.push(attr("kubernetes_exposure", generated_kubernetes_exposure));
        }
        body.push(attr(
            "deployment_kubernetes_settings",
            expr::raw(
                r#"merge(try(local.advanced_settings.kubernetes, {}), {
  cluster = merge(try(local.advanced_settings.kubernetes.cluster, {}), {
    ownership = var.kubernetes_cluster_mode == "create" ? "managed" : "existing"
  })
  exposure = jsondecode(try(local.advanced_settings.kubernetes.exposure, null) == null ? jsonencode(local.kubernetes_exposure) : jsonencode(local.advanced_settings.kubernetes.exposure))
})"#,
            ),
        ));
    }
    let deployment_settings = if setup_only {
        expr::object([
            ("deploymentModel", Expression::String("push".to_string())),
            (
                "updates",
                Expression::String("approval-required".to_string()),
            ),
            ("telemetry", Expression::String("off".to_string())),
            ("heartbeats", Expression::String("on".to_string())),
        ])
    } else {
        stack_settings_expression(
            target,
            stack_settings,
            profile,
            conditional_network_setting,
            kubernetes_network_gate,
            gke_cluster_network,
        )
    };
    // A protected install registers as protected: the signing settings the module pins ride in
    // the settings it reports, last, so nothing merged before them can change them.
    let deployment_settings = match &stack_settings.signing {
        Some(signing) => Expression::FuncCall(Box::new(
            hcl::expr::FuncCall::builder(Identifier::sanitized("merge"))
                .arg(deployment_settings)
                .arg(expr::object([(
                    "signing",
                    expr::object([
                        (
                            "fingerprint",
                            Expression::String(signing.fingerprint.clone()),
                        ),
                        ("channel", Expression::String(signing.channel.clone())),
                    ]),
                )]))
                .build(),
        )),
        None => deployment_settings,
    };
    body.push(attr("deployment_settings", deployment_settings));
    body.push(attr(
        "deployment_resources",
        crate::emitters::enabled::registration_list(registration_resources),
    ));

    if target.is_kubernetes() {
        for (name, value) in [
            ("kubernetes_kubeconfig", Expression::String(String::new())),
            ("kubernetes_kube_context", Expression::String(String::new())),
        ] {
            if !extra.contains_key(name) {
                body.push(attr(name, value));
            }
        }
    }

    for (name, value) in extra {
        if target.is_kubernetes() && name == "kubernetes_exposure" {
            continue;
        }
        body.push(attr(name, value.clone()));
    }
    Ok(Body::from(vec![Structure::Block(Block {
        identifier: Identifier::sanitized("locals"),
        labels: vec![],
        body: Body::from(body),
    })]))
}

fn region_expression(target: TerraformTarget) -> Expression {
    match target.cloud_platform() {
        alien_core::Platform::Aws => expr::raw("data.aws_region.current.region"),
        alien_core::Platform::Gcp => expr::raw("var.gcp_region"),
        alien_core::Platform::Azure => expr::raw("var.azure_location"),
        platform => Expression::String(platform.as_str().to_string()),
    }
}

fn management_config_expression(target: TerraformTarget, setup_only: bool) -> Expression {
    match (target.cloud_platform(), setup_only) {
        (alien_core::Platform::Aws, true) => expr::raw(
            r#"{
  platform        = "aws"
  managingRoleArn = var.managing_role_arn
}"#,
        ),
        (alien_core::Platform::Gcp, true) => expr::raw(
            r#"{
  platform            = "gcp"
  projectId           = var.gcp_project
  serviceAccountEmail = var.managing_service_account_email
  federationTrust = var.managing_oidc_issuer != "" ? { issuer = var.managing_oidc_issuer, subject = var.managing_oidc_subject } : null
}"#,
        ),
        (alien_core::Platform::Azure, true) => expr::raw(
            r#"{
  platform          = "azure"
  managingTenantId  = var.azure_managing_tenant_id
  oidcIssuer        = var.azure_oidc_issuer
  oidcSubject       = var.azure_oidc_subject
}"#,
        ),
        (alien_core::Platform::Aws, false) => expr::raw(
            r#"var.deployment_model == "push" ? {
  platform        = "aws"
  managingRoleArn = var.managing_role_arn
} : null"#,
        ),
        (alien_core::Platform::Gcp, false) => expr::raw(
            r#"var.deployment_model == "push" ? {
  platform            = "gcp"
  projectId           = var.gcp_project
  serviceAccountEmail = var.managing_service_account_email
  federationTrust = var.managing_oidc_issuer != "" ? { issuer = var.managing_oidc_issuer, subject = var.managing_oidc_subject } : null
} : null"#,
        ),
        (alien_core::Platform::Azure, false) => expr::raw(
            r#"var.deployment_model == "push" ? {
  platform          = "azure"
  managingTenantId  = var.azure_managing_tenant_id
  oidcIssuer        = var.azure_oidc_issuer
  oidcSubject       = var.azure_oidc_subject
} : null"#,
        ),
        (platform, _) => Expression::String(platform.as_str().to_string()),
    }
}

fn stack_settings_expression(
    target: TerraformTarget,
    stack_settings: &StackSettings,
    profile: alien_core::SetupConfigurationProfile,
    conditional_network_setting: Option<&(String, String)>,
    kubernetes_network_gate: Option<Option<&str>>,
    gke_cluster_network: bool,
) -> Expression {
    let operational = if profile == alien_core::SetupConfigurationProfile::Advanced {
        "var"
    } else {
        "local"
    };
    match target.cloud_platform() {
        alien_core::Platform::Aws
            if has_dynamic_aws_network_settings(stack_settings.network.as_ref()) =>
        {
            let network = r#"jsondecode(
    var.network_mode == "create-new" ? jsonencode({
      type              = "create"
      cidr              = var.vpc_cidr == "" ? null : var.vpc_cidr
      availabilityZones = var.availability_zones
    }) : var.network_mode == "use-existing" ? jsonencode({
      type             = "byo-vpc-aws"
      vpcId            = var.vpc_id
      publicSubnetIds  = compact([for id in var.public_subnet_ids : trimspace(id)])
      privateSubnetIds = compact([for id in var.private_subnet_ids : trimspace(id)])
      securityGroupIds = compact([for id in var.security_group_ids : trimspace(id)])
    }) : jsonencode({
      type = "use-default"
    })
  )"#;
            return expr::raw(format!(
                r#"merge(local.advanced_settings, {{
  deploymentModel = var.deployment_model
  updates    = {operational}.updates_mode
  telemetry  = {operational}.telemetry_mode
  heartbeats = {operational}.heartbeats_mode
  endpointAccess = var.endpoint_access
{network_in_object}}}{network_argument})"#,
                network_in_object = network_in_object(target, &network),
                network_argument = network_argument(target, &network, None, false),
            ));
        }
        alien_core::Platform::Gcp
            if has_dynamic_gcp_network_settings(stack_settings.network.as_ref()) =>
        {
            let network = r#"jsondecode(
    var.network_mode == "create-new" ? jsonencode({
      type              = "create"
      cidr              = var.network_cidr == "" ? null : var.network_cidr
      availabilityZones = var.availability_zones
    }) : var.network_mode == "use-existing" ? jsonencode({
      type        = "byo-vpc-gcp"
      networkName = var.network_name
      subnetName  = var.subnet_name
      region      = var.network_region == "" ? var.gcp_region : var.network_region
    }) : jsonencode({
      type = "use-default"
    })
  )"#;
            return expr::raw(format!(
                r#"merge(local.advanced_settings, {{
  deploymentModel = var.deployment_model
  updates    = {operational}.updates_mode
  telemetry  = {operational}.telemetry_mode
  heartbeats = {operational}.heartbeats_mode
  endpointAccess = var.endpoint_access
{network_in_object}}}{network_argument})"#,
                network_in_object = network_in_object(target, &network),
                network_argument = network_argument(
                    target,
                    &network,
                    kubernetes_network_gate,
                    gke_cluster_network
                ),
            ));
        }
        _ if target.is_kubernetes() => {
            // The deployer's own network setting (advanced settings) overrides the default.
            let default_network = conditional_network_setting
                .map(|(gate, json)| {
                    format!(
                        "jsondecode({gate_expr} ? jsonencode({{ network = jsondecode({json:?}) }}) : \"{{}}\"), ",
                        gate_expr = crate::emitters::enabled::gate_variable(gate),
                    )
                })
                .unwrap_or_default();
            return expr::raw(format!(
                r#"merge({default_network}local.advanced_settings, {{
  deploymentModel = var.deployment_model
  updates    = {operational}.updates_mode
  telemetry  = {operational}.telemetry_mode
  heartbeats = {operational}.heartbeats_mode
  endpointAccess = var.endpoint_access
  kubernetes = local.deployment_kubernetes_settings
}})"#,
            ));
        }
        _ => {
            return expr::raw(format!(
                r#"merge(local.advanced_settings, {{
  deploymentModel = var.deployment_model
  updates    = {operational}.updates_mode
  telemetry  = {operational}.telemetry_mode
  heartbeats = {operational}.heartbeats_mode
  endpointAccess = var.endpoint_access
}})"#,
            ));
        }
    }
}

/// The registration's `network` setting, inside the settings object. A Kubernetes module can
/// attach to an existing cluster, whose own network is the network, so it registers no network
/// setting then (see `network_argument`); other modules always register one.
fn network_in_object(target: TerraformTarget, network: &str) -> String {
    if target.is_kubernetes() {
        "  kubernetes = local.deployment_kubernetes_settings\n".to_string()
    } else {
        format!("  network = {network}\n\n")
    }
}

/// The last `merge` argument: the network setting of a Kubernetes module that creates its cluster.
fn network_argument(
    target: TerraformTarget,
    network: &str,
    existing_cluster_network_gate: Option<Option<&str>>,
    cluster_network: bool,
) -> String {
    if !target.is_kubernetes() {
        return String::new();
    }
    // An existing GKE cluster keeps a network only for a stack that needs one, and it is the
    // cluster's own: the registration describes it as one the deployer brought.
    let existing = match (target, existing_cluster_network_gate) {
        (TerraformTarget::Gke, Some(gate)) => {
            let gate_expr = gate.map_or_else(
                || "true".to_string(),
                crate::emitters::enabled::gate_variable,
            );
            if cluster_network {
                format!(
                    "{gate_expr} && !local.deployment_requests_network ? jsonencode({{ network = local.{in_use} ? {{ type = \"byo-vpc-gcp\", networkName = local.{name}, subnetName = local.{subnet}, region = local.{region} }} : {network} }}) : \"{{}}\"",
                    in_use = crate::emitters::gcp::network::EXISTING_CLUSTER_NETWORK_IN_USE,
                    name = crate::emitters::gcp::network::EXISTING_CLUSTER_NETWORK_NAME,
                    subnet = crate::emitters::gcp::network::EXISTING_CLUSTER_SUBNET_NAME,
                    region = crate::emitters::gcp::network::EXISTING_CLUSTER_NETWORK_REGION,
                )
            } else {
                // The module's own network inputs apply: the setting follows `network_mode`.
                format!(
                    "{gate_expr} && !local.deployment_requests_network ? jsonencode({{ network = {network} }}) : \"{{}}\""
                )
            }
        }
        _ => "\"{}\"".to_string(),
    };
    format!(
        ", jsondecode(var.kubernetes_cluster_mode == \"create\" ? jsonencode({{ network = {network} }}) : {existing})"
    )
}

fn deployment_model(model: DeploymentModel) -> &'static str {
    match model {
        DeploymentModel::Push => "push",
        DeploymentModel::Pull => "pull",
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

/// A setup-only module grants access to existing resources and deploys nothing, so it renders no
/// deployment settings (`local.advanced_settings` is not declared).
pub(crate) fn is_setup_only(stack: &Stack, stack_settings: &StackSettings) -> bool {
    stack_settings.setup_management != alien_core::SetupManagement::Automatic
        && stack
            .resources
            .values()
            .any(|entry| alien_core::remote_bindings::remote_binding_for_entry(entry).is_some())
        && !stack
            .resources
            .values()
            .any(|entry| entry.lifecycle == ResourceLifecycle::Live)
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

fn has_dynamic_gcp_network_settings(network: Option<&NetworkSettings>) -> bool {
    matches!(network, Some(NetworkSettings::Create { .. }))
}

fn registration_body(
    target: TerraformTarget,
    setup_import_format_version: u32,
    setup_management: alien_core::SetupManagement,
    registration: Option<&TerraformRegistration>,
    setup_identity: Option<&TerraformSetupIdentity>,
    protected: bool,
    depends_on: &[Expression],
    input_values: Expression,
) -> Result<Body> {
    let verified = verified_setup::supported(target, setup_management, registration);
    let mut depends_on = depends_on.to_vec();
    if verified {
        depends_on.extend(verified_setup::reserve_dependencies(target));
    }
    let depends_on_attr = (!depends_on.is_empty()).then(|| {
        attr(
            "depends_on",
            Expression::Array(depends_on.iter().cloned().collect()),
        )
    });
    if let Some(registration) = registration {
        // Attributes shared by the registration and the verified-setup observer.
        let mut common = vec![
            attr("name", expr::raw("local.deployment_name")),
            attr("resource_prefix", expr::raw("local.resource_prefix")),
            attr(
                "setup_target",
                Expression::String(registration.setup_target.clone()),
            ),
            attr(
                "setup_import_format_version",
                Expression::Number(hcl::Number::from(i64::from(setup_import_format_version))),
            ),
            attr(
                "setup_fingerprint",
                Expression::String(registration.setup_fingerprint.clone()),
            ),
            attr(
                "setup_fingerprint_version",
                Expression::Number(hcl::Number::from(i64::from(
                    registration.setup_fingerprint_version,
                ))),
            ),
            attr("platform", expr::raw("local.deployment_platform")),
            attr("region", expr::raw("local.deployment_region")),
            attr("management_url", expr::raw("var.management_url")),
            attr(
                "management_config",
                expr::raw("jsondecode(jsonencode(local.deployment_management_config))"),
            ),
            attr(
                "stack_settings",
                expr::raw("jsondecode(jsonencode(local.deployment_settings))"),
            ),
            attr("resources", expr::raw("local.deployment_resources")),
        ];
        if !expression_is_empty_object(&input_values) {
            common.push(attr("input_values", input_values));
        }
        if let Some(release_id) = &registration.release_id {
            common.push(attr("release_id", Expression::String(release_id.clone())));
        }
        if target.is_kubernetes() {
            common.push(attr(
                "base_platform",
                expr::raw("local.deployment_base_platform"),
            ));
        }
        let mut lifecycle = setup_management_precondition(setup_management);
        let mut body = if verified {
            if let Structure::Block(lifecycle) = &mut lifecycle {
                for precondition in verified_setup::reserve_preconditions(target) {
                    lifecycle.body.0.push(nested(precondition));
                }
            }
            verified_setup::reserve_attributes(target)
        } else {
            // The install token goes to the provider, not to a resource
            // argument that would be kept in Terraform state.
            Vec::new()
        };
        body.insert(0, lifecycle);
        body.extend(common.iter().cloned());
        if let Some(depends_on_attr) = depends_on_attr {
            body.push(depends_on_attr);
        }
        let mut module = Body::from(vec![Structure::Block(resource_block(
            &registration.provider_resource_type(),
            "this",
            body,
        ))]);
        if verified {
            module.0.push(nested(verified_setup::observe_block(
                target,
                registration,
                common,
            )));
        }
        return Ok(module);
    }

    let mut body = vec![attr(
        "input",
        expr::object(
            [
                ("platform", expr::raw("local.deployment_platform")),
                ("name", expr::raw("var.name")),
                ("resource_prefix", expr::raw("local.resource_prefix")),
                (
                    "setup_target",
                    Expression::String(
                        setup_identity
                            .map(|identity| identity.setup_target.clone())
                            .unwrap_or_default(),
                    ),
                ),
                (
                    "setup_import_format_version",
                    Expression::Number(hcl::Number::from(i64::from(setup_import_format_version))),
                ),
                (
                    "setup_fingerprint",
                    Expression::String(
                        setup_identity
                            .map(|identity| identity.setup_fingerprint.clone())
                            .unwrap_or_default(),
                    ),
                ),
                (
                    "setup_fingerprint_version",
                    Expression::Number(hcl::Number::from(i64::from(
                        setup_identity
                            .map(|identity| identity.setup_fingerprint_version)
                            .unwrap_or_default(),
                    ))),
                ),
                ("management_url", expr::raw("var.management_url")),
                (
                    "management_config",
                    expr::raw("local.deployment_management_config"),
                ),
                ("stack_settings", expr::raw("local.deployment_settings")),
                ("resources", expr::raw("local.deployment_resources")),
                ("inputValues", input_values),
            ]
            .into_iter()
            .chain(
                target
                    .is_kubernetes()
                    .then(|| ("basePlatform", expr::raw("local.deployment_base_platform"))),
            )
            // A protected module has no token or endpoint: the deploy CLI registers it.
            .filter(|(key, _)| !(protected && matches!(*key, "token" | "management_url"))),
        ),
    )];
    if let Some(depends_on_attr) = depends_on_attr {
        body.push(depends_on_attr);
    }

    body.push(setup_management_precondition(setup_management));
    Ok(Body::from(vec![Structure::Block(resource_block(
        "terraform_data",
        "deployment_registration",
        body,
    ))]))
}

/// Compare the merged settings without changing the caller's requested mode.
/// Only settings inputs are needed, so this can fail before resources exist.
/// The diagnostic reveals only enum labels, never arbitrary sensitive settings.
/// Mark each comparison sensitive before removing that mark: Terraform 1.5
/// rejects nonsensitive() on a plain value, including a missing-field fallback.
fn setup_management_precondition(mode: alien_core::SetupManagement) -> Structure {
    let expected = mode.as_str();
    nested(block(
        "lifecycle",
        [nested(block(
            "precondition",
            [
                attr(
                    "condition",
                    expr::raw(format!(
                        "try(local.deployment_settings.setupManagement, \"manual\") == \"{expected}\""
                    )),
                ),
                attr(
                    "error_message",
                    expr::raw(format!(
                        r#"format("This setup module was built for {expected} setup, but the settings request %s setup. Regenerate the setup artifact for the requested setup management.", nonsensitive(sensitive(try(local.deployment_settings.setupManagement == "manual", true))) ? "manual" : nonsensitive(sensitive(try(local.deployment_settings.setupManagement == "automatic", false))) ? "automatic" : "invalid")"#
                    )),
                ),
            ],
        ))],
    ))
}

fn terraform_input_values_expression(inputs: &[StackInputDefinition]) -> Expression {
    match terraform_input_values_source(inputs) {
        Some(source) => expr::raw(source),
        None => expr::raw("{}"),
    }
}

/// The HCL source of the deployer input-value map, `None` for a stack without
/// inputs — shared by the registration resource and the module output so both
/// carry the same map.
fn terraform_input_values_source(inputs: &[StackInputDefinition]) -> Option<String> {
    if inputs.is_empty() {
        return None;
    }

    let mut required_entries = Vec::new();
    let mut optional_maps = Vec::new();
    for input in inputs
        .iter()
        .filter(|input| input.provided_by.contains(&StackInputProvider::Deployer))
    {
        let variable = format!("var.{}", terraform_stack_input_variable_name(input));
        let entry = format!("{} = {variable}", input.id);
        if let Some(when) = &input.when {
            let active = format!(
                "var.{} == {}",
                stack_input_variable_name(&when.input),
                when.equals
            );
            optional_maps.push(format!(
                "({active}) && {variable} != null ? {{ {entry} }} : {{}}"
            ));
        } else if input.required || input.default.is_some() {
            required_entries.push(entry);
        } else {
            optional_maps.push(format!("{variable} == null ? {{}} : {{ {entry} }}"));
        }
    }

    let required_map = format!("{{ {} }}", required_entries.join(", "));
    if optional_maps.is_empty() {
        Some(required_map)
    } else {
        let mut maps = vec![required_map];
        maps.extend(optional_maps);
        Some(format!("merge({})", maps.join(", ")))
    }
}

fn expression_is_empty_object(expression: &Expression) -> bool {
    matches!(expression, Expression::Object(object) if object.is_empty())
}

/// The Remote Operator values Terraform layers over the provider's `helm_values`.
/// `pod_labels_when` guards the Secret UID label: the Helm release only exists when
/// `helm_install_enabled`, but the `helm_values` output also renders without it.
fn remote_operator_values_override(pod_labels_when: &str) -> String {
    format!(
        "yamlencode({{ remoteOperator = {{ enabled = var.remote_operator_enabled, existingSecret = {{ name = \"${{var.helm_release_name}}-remote\", encryptionKeySha256 = var.remote_operator_encryption_key != null ? sha256(var.remote_operator_encryption_key) : \"\" }}, bootstrapIdentity = var.remote_operator_bootstrap_identity, syncTokenRevision = var.remote_operator_sync_token_revision, collectorTokenRevision = var.remote_operator_collector_token != null ? sha256(var.remote_operator_collector_token) : \"\", serviceAccountAnnotations = {{}}, podLabels = {pod_labels_when} ? {{ \"alien.dev/credentials-secret-uid\" = kubernetes_secret_v1.remote_operator_credentials[0].metadata[0].uid }} : {{}} }} }})"
    )
}

/// The `helm_values` output (and the locals it reads): one YAML document equal to what the
/// `helm_release` receives as its values list, merged the way Helm merges values files (maps
/// merge by key, later wins). For a customer who installs the chart themselves
/// (`helm_install_enabled = false`).
fn helm_values_blocks(
    provider_resource: &str,
    product_remote_operator: bool,
    chart_infrastructure: Option<&Expression>,
) -> Vec<Structure> {
    let mut blocks = Vec::new();
    // The provider's values are named once, here; the release and the output read the local.
    let mut locals = vec![attr(
        "chart_values_provider_yaml",
        expr::raw(format!("{provider_resource}.this.helm_values")),
    )];
    let has_infrastructure = chart_infrastructure.is_some();
    if product_remote_operator || has_infrastructure {
        locals.push(attr(
            "chart_values_provider",
            expr::raw("yamldecode(local.chart_values_provider_yaml)"),
        ));
    }
    // Same order as the release's values list: provider, infrastructure, remoteOperator.
    // `infrastructure` replaces the provider's null.
    let mut layers = vec!["local.chart_values_provider".to_string()];
    if let Some(infrastructure) = chart_infrastructure {
        locals.push(attr(
            "chart_values_infrastructure",
            expr::object([("infrastructure", infrastructure.clone())]),
        ));
        layers.push("local.chart_values_infrastructure".to_string());
    }
    if product_remote_operator {
        locals.push(attr(
            "chart_values_remote_operator",
            expr::raw(format!(
                "yamldecode({})",
                remote_operator_values_override(
                    "var.helm_install_enabled && var.remote_operator_enabled"
                )
            )),
        ));
        // Terraform's `merge` is shallow; the override replaces `remoteOperator` keys and
        // merges the maps inside it, so merge those levels explicitly.
        layers.push("{ remoteOperator = merge(try(local.chart_values_provider.remoteOperator, {}), local.chart_values_remote_operator.remoteOperator, { for key in [\"existingSecret\", \"podLabels\", \"serviceAccountAnnotations\"] : key => merge(try(local.chart_values_provider.remoteOperator[key], {}), local.chart_values_remote_operator.remoteOperator[key]) }) }".to_string());
    }
    let value = if layers.len() > 1 {
        format!("yamlencode(merge({}))", layers.join(", "))
    } else {
        "local.chart_values_provider_yaml".to_string()
    };
    blocks.push(Structure::Block(block("locals", locals)));
    blocks.push(Structure::Block(Block {
        identifier: Identifier::sanitized("output"),
        labels: vec![BlockLabel::String("helm_values".to_string())],
        body: Body::from(vec![
            attr("value", expr::raw(value)),
            attr(
                "description",
                Expression::String(
                    "The Helm chart values Terraform installs with, as one YAML document. With `helm_install_enabled = false`, save it (`terraform output -raw helm_values > values.yaml`) and install the chart with `-f values.yaml`."
                        .to_string(),
                ),
            ),
            attr("sensitive", Expression::Bool(true)),
        ]),
    }));
    blocks
}

fn helm_install_body(
    registration: &TerraformRegistration,
    product_remote_operator: bool,
    requires_remote_operator_collector_token: bool,
    guard_after: &[String],
    chart_infrastructure: Option<&Expression>,
) -> Body {
    let provider_resource = registration.provider_resource_type();
    let mut resources = Vec::new();
    if product_remote_operator {
        resources.push(Structure::Block(resource_block(
            "kubernetes_namespace_v1",
            "runtime",
            [
                attr(
                    "count",
                    expr::raw("var.kubernetes_namespace_create ? 1 : 0"),
                ),
                nested(block(
                    "metadata",
                    [attr("name", expr::raw("var.kubernetes_namespace"))],
                )),
            ],
        )));
        resources.push(Structure::Block(block(
            "locals",
            [attr(
                "remote_operator_requested_managed",
                expr::raw("var.helm_install_enabled && var.remote_operator_enabled"),
            )],
        )));
        resources.push(Structure::Block(resource_block(
            "terraform_data",
            "remote_operator_ownership",
            [
                attr(
                    "input",
                    expr::object([
                        (
                            "managed",
                            expr::raw("local.remote_operator_requested_managed"),
                        ),
                        ("namespace", expr::raw("var.kubernetes_namespace")),
                        ("release", expr::raw("var.helm_release_name")),
                    ]),
                ),
                nested(block(
                    "lifecycle",
                    [attr("ignore_changes", expr::raw("[input]"))],
                )),
            ],
        )));
        resources.push(Structure::Block(block(
            "locals",
            [
                attr(
                    "remote_operator_pinned_ownership",
                    expr::raw("terraform_data.remote_operator_ownership.input"),
                ),
                attr(
                    "remote_operator_inspect_lifecycle",
                    expr::raw("local.remote_operator_requested_managed || local.remote_operator_pinned_ownership.managed"),
                ),
                attr(
                    "remote_operator_lifecycle_namespace",
                    expr::raw("local.remote_operator_pinned_ownership.managed ? local.remote_operator_pinned_ownership.namespace : var.kubernetes_namespace"),
                ),
                attr(
                    "remote_operator_lifecycle_release",
                    expr::raw("local.remote_operator_pinned_ownership.managed ? local.remote_operator_pinned_ownership.release : var.helm_release_name"),
                ),
            ],
        )));
        resources.push(Structure::Block(data_block(
            "kubernetes_resources",
            "remote_operator_namespace",
            [
                attr(
                    "count",
                    expr::raw("local.remote_operator_inspect_lifecycle ? 1 : 0"),
                ),
                attr("api_version", Expression::String("v1".to_string())),
                attr("kind", Expression::String("Namespace".to_string())),
                attr(
                    "field_selector",
                    expr::raw("\"metadata.name=${local.remote_operator_lifecycle_namespace}\""),
                ),
            ],
        )));
        resources.push(Structure::Block(block(
            "locals",
            [
                attr(
                    "remote_operator_release_prefix",
                    expr::raw(
                        "trim(substr(replace(lower(local.remote_operator_lifecycle_release), \"/[^a-z0-9-]+/\", \"-\"), 0, min(21, length(replace(lower(local.remote_operator_lifecycle_release), \"/[^a-z0-9-]+/\", \"-\")))), \"-\")",
                    ),
                ),
                attr(
                    "remote_operator_identity_record_name",
                    expr::raw(
                        "\"${local.remote_operator_release_prefix}-remote-operator-${substr(sha256(\"${local.remote_operator_lifecycle_namespace}/${local.remote_operator_lifecycle_release}\"), 0, 16)}\"",
                    ),
                ),
                attr(
                    "remote_operator_namespace_exists",
                    expr::raw(
                        "local.remote_operator_inspect_lifecycle ? length(data.kubernetes_resources.remote_operator_namespace[0].objects) != 0 : false",
                    ),
                ),
            ],
        )));
        resources.push(Structure::Block(data_block(
            "kubernetes_resources",
            "remote_operator_identity_records",
            [
                attr(
                    "count",
                    expr::raw("local.remote_operator_inspect_lifecycle ? 1 : 0"),
                ),
                attr("api_version", Expression::String("v1".to_string())),
                attr(
                    "kind",
                    expr::raw(
                        "local.remote_operator_namespace_exists ? \"ConfigMap\" : \"Namespace\"",
                    ),
                ),
                attr(
                    "namespace",
                    expr::raw(
                        "local.remote_operator_namespace_exists ? local.remote_operator_lifecycle_namespace : null",
                    ),
                ),
                attr(
                    "field_selector",
                    expr::raw(
                        "local.remote_operator_namespace_exists ? \"metadata.name=${local.remote_operator_identity_record_name}\" : \"metadata.name=${local.remote_operator_lifecycle_namespace}\"",
                    ),
                ),
            ],
        )));
        resources.push(Structure::Block(data_block(
            "kubernetes_resources",
            "remote_operator_credentials",
            [
                attr(
                    "count",
                    expr::raw(
                        "local.remote_operator_inspect_lifecycle && local.remote_operator_namespace_exists ? 1 : 0",
                    ),
                ),
                attr("api_version", Expression::String("v1".to_string())),
                attr("kind", Expression::String("Secret".to_string())),
                attr(
                    "namespace",
                    expr::raw("local.remote_operator_lifecycle_namespace"),
                ),
                attr(
                    "field_selector",
                    expr::raw(
                        "\"metadata.name=${local.remote_operator_lifecycle_release}-remote\"",
                    ),
                ),
            ],
        )));
        resources.push(Structure::Block(block(
            "locals",
            [
                attr(
                    "remote_operator_identity_record_count",
                    expr::raw("local.remote_operator_inspect_lifecycle ? length(data.kubernetes_resources.remote_operator_identity_records[0].objects) : 0"),
                ),
                attr(
                    "remote_operator_persisted_sync_token_revision",
                    expr::raw(
                        "local.remote_operator_namespace_exists ? (length(data.kubernetes_resources.remote_operator_credentials[0].objects) != 0 ? try(tonumber(data.kubernetes_resources.remote_operator_credentials[0].objects[0].metadata.annotations[\"alien.dev/sync-token-revision\"]), 0) : 0) : 0",
                    ),
                ),
            ],
        )));
        resources.push(Structure::Block(resource_block(
            "terraform_data",
            "remote_operator_lifecycle_guard",
            [
                attr(
                    "input",
                    Expression::String("remote-operator-lifecycle".to_string()),
                ),
                nested(block(
                    "lifecycle",
                    [nested(block(
                        "precondition",
                        [
                            attr(
                                "condition",
                                expr::raw("local.remote_operator_pinned_ownership.managed ? (local.remote_operator_requested_managed && var.kubernetes_namespace == local.remote_operator_pinned_ownership.namespace && var.helm_release_name == local.remote_operator_pinned_ownership.release) : !local.remote_operator_requested_managed"),
                            ),
                            attr(
                                "error_message",
                                Expression::String("Remote Operator ownership is pinned in Terraform state. Before first enable from an existing disabled state, arm it with `terraform apply -replace=terraform_data.remote_operator_ownership` while both enable flags and the final namespace/release are set. Afterward keep both enabled at those coordinates, or use terraform destroy for explicit retirement.".to_string()),
                            ),
                        ],
                    ))],
                )),
            ],
        )));
        resources.push(Structure::Block(resource_block(
            "kubernetes_secret_v1",
            "remote_operator_credentials",
            [
                attr(
                    "count",
                    expr::raw(
                        "var.helm_install_enabled && var.remote_operator_enabled ? 1 : 0",
                    ),
                ),
                nested(block(
                    "metadata",
                    [
                        attr(
                            "name",
                            expr::raw("\"${var.helm_release_name}-remote\""),
                        ),
                        attr("namespace", expr::raw("var.kubernetes_namespace")),
                        attr(
                            "annotations",
                            expr::raw(
                                "{ \"alien.dev/sync-token-revision\" = tostring(var.remote_operator_sync_token_revision) }",
                            ),
                        ),
                    ],
                )),
                attr(
                    "data",
                    expr::raw("{ \"sync-token\" = var.remote_operator_sync_token != null ? var.remote_operator_sync_token : \"\", \"encryption-key\" = var.remote_operator_encryption_key != null ? var.remote_operator_encryption_key : \"\", \"collector-token\" = var.remote_operator_collector_token != null ? var.remote_operator_collector_token : \"\" }"),
                ),
                attr("type", Expression::String("Opaque".to_string())),
                nested(block(
                    "lifecycle",
                    [
                        attr(
                            "ignore_changes",
                            expr::raw("[data[\"encryption-key\"]]"),
                        ),
                        nested(block(
                            "precondition",
                            [
                                attr(
                                    "condition",
                                    expr::raw("(!var.remote_operator_enabled && local.remote_operator_identity_record_count == 0) || var.remote_operator_sync_token != null"),
                                ),
                                attr(
                                    "error_message",
                                    Expression::String("remote_operator_sync_token is required while Remote Operator identity records are retained.".to_string()),
                                ),
                            ],
                        )),
                        nested(block(
                            "precondition",
                            [
                                attr(
                                    "condition",
                                    expr::raw("(!var.remote_operator_enabled && local.remote_operator_identity_record_count == 0) || var.remote_operator_encryption_key != null"),
                                ),
                                attr(
                                    "error_message",
                                    Expression::String("remote_operator_encryption_key is required while Remote Operator identity records are retained.".to_string()),
                                ),
                            ],
                        )),
                        nested(block(
                            "precondition",
                            [
                                attr(
                                    "condition",
                                    expr::raw("var.remote_operator_sync_token_revision >= local.remote_operator_persisted_sync_token_revision"),
                                ),
                                attr(
                                    "error_message",
                                    Expression::String(
                                        "remote_operator_sync_token_revision must not decrease from the revision persisted in the Remote Operator credentials Secret."
                                            .to_string(),
                                    ),
                                ),
                            ],
                        )),
                    ]
                    .into_iter()
                    .chain(requires_remote_operator_collector_token.then(|| {
                        nested(block(
                            "precondition",
                            [
                                attr(
                                    "condition",
                                    expr::raw("var.remote_operator_collector_token != null"),
                                ),
                                attr(
                                    "error_message",
                                    Expression::String(
                                        "remote_operator_collector_token is required while this product chart's Remote Operator log collector is enabled."
                                            .to_string(),
                                    ),
                                ),
                            ],
                        ))
                    })),
                )),
                attr(
                    "depends_on",
                    Expression::Array(vec![
                        expr::raw(format!("{provider_resource}.this")),
                        expr::raw("kubernetes_namespace_v1.runtime"),
                        expr::raw("terraform_data.remote_operator_lifecycle_guard"),
                    ]),
                ),
            ],
        )));
    }

    // The provider's `helm_values` render `infrastructure: null`; the entry after it sets the
    // bindings of the resources this module created, so the release the module installs gets
    // the same value as the `chart_infrastructure_json` output.
    let mut values = vec![expr::raw("local.chart_values_provider_yaml")];
    if let Some(infrastructure) = chart_infrastructure {
        values.push(expr::yamlencode(expr::object([(
            "infrastructure",
            infrastructure.clone(),
        )])));
    }
    if product_remote_operator {
        // Carry the setup-created Secret UID into the pod template. Besides
        // making a Secret recreation restart the Operator, the computed value
        // keeps Helm planning deferred until the Secret exists. That is
        // required because the chart's server-side `lookup` checks cannot
        // validate a Secret that Terraform has only planned to create.
        values.push(expr::raw(remote_operator_values_override(
            "var.remote_operator_enabled",
        )));
    }
    let values = Expression::Array(values);
    let mut helm_body = vec![
        attr("count", expr::raw("var.helm_install_enabled ? 1 : 0")),
        attr("name", expr::raw("var.helm_release_name")),
        attr("namespace", expr::raw("var.kubernetes_namespace")),
        attr(
            "create_namespace",
            Expression::Bool(!product_remote_operator),
        ),
        attr("chart", expr::raw("var.helm_chart")),
        attr("values", values),
    ];
    if product_remote_operator {
        helm_body.extend([
            attr("atomic", Expression::Bool(true)),
            // Do not enable cleanup_on_fail: an enabled upgrade can create
            // durable identity proof that must survive the atomic rollback
            // for the disabled release's uninstall hook to retire safely.
            // A disabled bridge must prune every older, pre-guard revision
            // before first enable. Once enabled, retain the guarded previous
            // revision for Helm's atomic rollback.
            attr(
                "max_history",
                expr::raw("var.remote_operator_enabled ? 2 : 1"),
            ),
            attr("wait", Expression::Bool(true)),
        ]);
    }
    // The chart's setup check runs as a Helm hook, and the provider applies this timeout to each
    // hook: the default (300 s) is shorter than the check's budget on slow-start runtimes.
    helm_body.push(attr("timeout", Expression::Number(900.into())));
    helm_body.push(attr(
        "depends_on",
        Expression::Array(if product_remote_operator {
            vec![
                expr::raw("kubernetes_secret_v1.remote_operator_credentials"),
                expr::raw("terraform_data.remote_operator_lifecycle_guard"),
            ]
        } else {
            vec![expr::raw(format!("{provider_resource}.this"))]
        }),
    ));
    resources.push(Structure::Block(resource_block(
        "helm_release",
        "runtime",
        helm_body,
    )));
    resources.extend(helm_values_blocks(
        &provider_resource,
        product_remote_operator,
        chart_infrastructure,
    ));
    // Terraform destroys a resource before the ones it depends on, so this guard
    // goes first, while the Operator still runs. Its Delete detaches the
    // deployment, or stops the destroy with the order to follow when retained
    // data blocks that. Creating it changes nothing.
    if registration.destroy_guard {
        resources.push(Structure::Block(resource_block(
            &format!("{}_destroy_guard", registration.provider_name),
            "this",
            [
                attr("management_url", expr::raw("var.management_url")),
                attr(
                    "deployment_id",
                    expr::raw(format!("{provider_resource}.this.deployment_id")),
                ),
                attr(
                    "deployment_token",
                    expr::raw(format!("{provider_resource}.this.deployment_token")),
                ),
                attr(
                    "depends_on",
                    Expression::Array(
                        [
                            format!("{provider_resource}.this"),
                            "helm_release.runtime".to_string(),
                        ]
                        .into_iter()
                        .chain(
                            guard_after
                                .iter()
                                .filter(|address| {
                                    **address != format!("{provider_resource}.this")
                                        && *address != "helm_release.runtime"
                                })
                                .cloned(),
                        )
                        .map(expr::raw)
                        .collect(),
                    ),
                ),
            ],
        )));
    }
    Body::from(resources)
}

/// Addresses of every `resource` block in the module's `.tf` files except
/// `exclude`, sorted.
fn managed_resource_addresses(
    files: &IndexMap<String, String>,
    exclude: &str,
) -> Result<Vec<String>> {
    let mut addresses = std::collections::BTreeSet::new();
    for (name, contents) in files {
        if !name.ends_with(".tf") {
            continue;
        }
        let body = hcl::parse(contents).into_alien_error().map_err(|err| {
            AlienError::new(ErrorData::TemplateSerializationFailed {
                format: "Terraform HCL".to_string(),
                reason: format!("{name} does not parse: {err}"),
            })
        })?;
        for block in body
            .blocks()
            .filter(|block| block.identifier() == "resource")
        {
            if let [kind, label] = block.labels() {
                addresses.insert(format!("{}.{}", kind.as_str(), label.as_str()));
            }
        }
    }
    addresses.remove(exclude);
    Ok(addresses.into_iter().collect())
}

fn outputs_body(
    target: TerraformTarget,
    setup_import_format_version: u32,
    registration: Option<&TerraformRegistration>,
    setup_identity: Option<&TerraformSetupIdentity>,
    protected_outputs: Vec<(&'static str, Expression, &'static str)>,
    stack_inputs: &[StackInputDefinition],
    deployer_secret_outputs: Vec<(String, Expression, String)>,
) -> Body {
    let mut outputs = vec![
        (
            "deployment_target",
            Expression::String(target.name().to_string()),
            "Terraform module target.",
        ),
        (
            "deployment_resource_prefix",
            expr::raw("local.resource_prefix"),
            "Physical resource prefix.",
        ),
        (
            "deployment_platform",
            expr::raw("local.deployment_platform"),
            "Target platform.",
        ),
        (
            "deployment_region",
            expr::raw("local.deployment_region"),
            "Target cloud region or location.",
        ),
        (
            "deployment_setup_target",
            Expression::String(
                setup_identity
                    .map(|identity| identity.setup_target.clone())
                    .unwrap_or_default(),
            ),
            "Setup target.",
        ),
        (
            "deployment_setup_import_format_version",
            Expression::Number(hcl::Number::from(i64::from(setup_import_format_version))),
            "Setup registration payload format version.",
        ),
        (
            "deployment_setup_fingerprint",
            Expression::String(
                setup_identity
                    .map(|identity| identity.setup_fingerprint.clone())
                    .unwrap_or_default(),
            ),
            "Setup compatibility fingerprint.",
        ),
        (
            "deployment_setup_fingerprint_version",
            Expression::Number(hcl::Number::from(i64::from(
                setup_identity
                    .map(|identity| identity.setup_fingerprint_version)
                    .unwrap_or_default(),
            ))),
            "Setup fingerprint algorithm version.",
        ),
        (
            "deployment_management_config",
            expr::raw("jsonencode(local.deployment_management_config)"),
            "Deployment registration management configuration JSON.",
        ),
        (
            "deployment_stack_settings",
            expr::raw("jsonencode(local.deployment_settings)"),
            "Deployment registration settings JSON.",
        ),
        (
            "deployment_resources",
            expr::raw("jsonencode(local.deployment_resources)"),
            "Deployment registration resource metadata JSON.",
        ),
    ];
    // Registration flows managed outside Terraform rebuild the import request
    // from these outputs, so the deployer's input answers must ride along —
    // without them a live `.enabled(input)` gate falls back to its declared
    // default at import and an accepted workload never provisions.
    if let Some(source) = terraform_input_values_source(stack_inputs) {
        outputs.push((
            "deployment_input_values",
            expr::raw(format!("jsonencode({source})")),
            "Deployer input values JSON for registration flows managed outside Terraform.",
        ));
    }
    outputs.extend(protected_outputs);
    if let Some(registration) = registration {
        outputs.push((
            "deployment_id",
            expr::raw(format!(
                "{}.this.deployment_id",
                registration.provider_resource_type()
            )),
            "Deployment id assigned by the Terraform registration provider.",
        ));
    }
    if target.is_kubernetes() {
        outputs.push((
            "deployment_base_platform",
            expr::raw("local.deployment_base_platform"),
            "Base cloud platform for Kubernetes targets.",
        ));
        outputs.push((
            "kubernetes_namespace",
            expr::raw("var.kubernetes_namespace"),
            "Kubernetes namespace for runtime resources.",
        ));
        outputs.push((
            "kubernetes_kubeconfig",
            expr::raw("local.kubernetes_kubeconfig"),
            "Kubeconfig for managed Kubernetes clusters created by this module.",
        ));
        outputs.push((
            "kubernetes_kube_context",
            expr::raw("local.kubernetes_kube_context"),
            "Kube context for managed Kubernetes clusters created by this module.",
        ));
        if target == TerraformTarget::Eks {
            outputs.push((
                "kubernetes_update_kubeconfig_command",
                expr::template(
                    "AWS_PROFILE=<target-profile> aws eks update-kubeconfig --region ${local.deployment_region} --name ${local.kubernetes_kube_context} --alias ${local.kubernetes_kube_context}"
                        .to_string(),
                ),
                "AWS CLI command template for configuring kubectl access to the target EKS cluster.",
            ));
        }
    }

    let blocks: Vec<Structure> = outputs
        .into_iter()
        .map(|(name, value, description)| (name.to_string(), value, description.to_string()))
        .chain(deployer_secret_outputs)
        .map(|(name, value, description)| {
            let mut body = vec![
                attr("value", value),
                attr("description", Expression::String(description)),
            ];
            if name == "deployment_stack_settings" || name == "kubernetes_kubeconfig" {
                body.push(attr("sensitive", Expression::Bool(true)));
            }

            nested(Block {
                identifier: Identifier::sanitized("output"),
                labels: vec![BlockLabel::String(name)],
                body: Body::from(body),
            })
        })
        .collect();

    Body::from(blocks)
}

/// What only a protected module outputs: the rest of what `register --import terraform` sends
/// (the deployment name; the registration resource took it from `var.name`) and, on Azure, the
/// signing vault `verify` reads the ledger from.
fn protected_outputs(
    target: TerraformTarget,
    settings: &StackSettings,
    management_label: Option<&str>,
) -> Vec<(&'static str, Expression, &'static str)> {
    if settings.signing.is_none() {
        return Vec::new();
    }
    let mut outputs = vec![(
        "deployment_name",
        expr::raw("local.deployment_name"),
        "Deployment name for registration.",
    )];
    if let (TerraformTarget::Azure, Some(management)) = (target, management_label) {
        outputs.push((
            "deployment_signing_vault",
            expr::traversal([
                "azurerm_key_vault",
                &format!("{management}_signing"),
                "name",
            ]),
            "Key Vault holding the install's signing ledger.",
        ));
    }
    outputs
}

fn resource_inventory(stack: &Stack, fragments: &IndexMap<String, TfFragment>) -> String {
    if !stack
        .resources
        .values()
        .any(|entry| entry.display_name.is_some() || entry.description.is_some())
    {
        return String::new();
    }
    let mut text = String::from(
        "## Resources\n\nNames and purpose are authored documentation. Setup components below are derived from this module; review their `.tf` files for permissions and deletion policies. Frozen resources are setup-owned; Live resources are runtime-owned.\n\n| Name | ID | Purpose | Lifecycle | Setup components |\n| --- | --- | --- | --- | --- |\n",
    );
    for (id, entry) in &stack.resources {
        let components = fragments
            .get(id)
            .map(|fragment| {
                fragment
                    .resource_blocks
                    .iter()
                    .map(|block| {
                        block
                            .labels
                            .iter()
                            .map(|label| label.as_str())
                            .collect::<Vec<_>>()
                            .join(".")
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        text.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            markdown_cell(entry.display_name_or_id()),
            markdown_cell(id),
            markdown_cell(entry.description.as_deref().unwrap_or("")),
            match entry.lifecycle {
                ResourceLifecycle::Frozen => "Frozen",
                ResourceLifecycle::Live => "Live",
            },
            markdown_cell(&components)
        ));
    }
    text.push('\n');
    text
}

fn markdown_cell(value: &str) -> String {
    let mut escaped = String::new();
    for c in value.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '\n' | '\r' => escaped.push(' '),
            '|' | '\\' | '`' | '*' | '_' | '[' | ']' => {
                escaped.push('\\');
                escaped.push(c);
            }
            _ => escaped.push(c),
        }
    }
    escaped
}

fn readme_md(
    stack: &Stack,
    resource_inventory: &str,
    target: TerraformTarget,
    registration: Option<&TerraformRegistration>,
    display_name: Option<&str>,
    stack_settings: &StackSettings,
    helm_install: Option<&TerraformHelmInstall>,
    product_remote_operator: bool,
    requires_remote_operator_collector_token: bool,
    stack_inputs: &[StackInputDefinition],
    emits_azapi_resource: bool,
    emits_azure_kv_tables: bool,
    profile: alien_core::SetupConfigurationProfile,
    erase_vault_helper: bool,
) -> String {
    let protected = stack_settings.signing.is_some();
    let required_env = if protected {
        format!("export TF_VAR_name=\"{}\"", stack.id())
    } else if registration.is_some() {
        "export TF_VAR_token=\"...\"".to_string()
    } else {
        format!("export TF_VAR_name=\"{}\"", stack.id())
    };
    let registration_note = if protected {
        "This module carries no registration provider. After `terraform apply`, register it from the directory you applied in with the deploy CLI:\n\n```bash\n<deploy-cli> register --import terraform --dir . --token \"...\"\n```\n\nIt reads `terraform output -json` and sends the outputs below.\n".to_string()
    } else {
        registration
        .map(|_| {
            "Terraform registers the deployment after the setup resources are ready. The registration step consumes `local.deployment_management_config`, `local.deployment_settings`, and `local.deployment_resources`; keep those values intact if your organization wraps this module.\n".to_string()
        })
        .unwrap_or_else(|| {
            "This module exposes `deployment_management_config`, `deployment_stack_settings`, `deployment_resources`, and (when the stack declares deployer inputs) `deployment_input_values` outputs for registration flows managed outside Terraform.\n".to_string()
        })
    };

    // An installer reads "apply succeeded" as "the package is installed". For a runtime-built
    // sandbox that is not true, and the gap is minutes long, so the note sits right under the
    // apply step. Not on a Kubernetes target: the sandbox is skipped there, so no build follows.
    let live_sandboxes: Vec<&Sandbox> = if target.is_kubernetes() {
        Vec::new()
    } else {
        stack
            .resources
            .values()
            .filter(|entry| entry.lifecycle == ResourceLifecycle::Live)
            .filter_map(|entry| entry.config.downcast_ref::<Sandbox>())
            .collect()
    };
    let runtime_sandbox_note = if live_sandboxes.is_empty() {
        String::new()
    } else {
        // The inventory matches the emitter: a restricted sandbox installs its egress apparatus
        // at setup, an open one emits none of it, and naming an absent resource sends an
        // approver looking for it.
        let scaffolding = if live_sandboxes
            .iter()
            .any(|sandbox| alien_core::sandbox_egress::sandbox_needs_connector(stack, sandbox))
        {
            "build scaffolding — the build role, egress connector, operator role, and security \
             group —"
        } else {
            "build role"
        };
        format!(
            "\nA completed apply installs the sandbox's {scaffolding} but not the sandbox image \
             itself. The image is built after the deployment registers, and the deployment's \
             status reports when the sandbox can accept sessions.\n"
        )
    };

    let deployment_name_default = default_deployment_name(display_name, stack.id());
    let display_name = display_name.unwrap_or_else(|| stack.id());
    let mut input_sections = vec![if protected {
        "Required:\n\n- `name`: deployment name to include in the registration metadata: lowercase letters, numbers, and single hyphens.".to_string()
    } else {
        readme_required_inputs(
            registration
                .is_some()
                .then_some(deployment_name_default.as_str()),
            stack_settings.setup_management == alien_core::SetupManagement::Automatic,
        )
    }];
    if !protected
        && verified_setup::supported(target, stack_settings.setup_management, registration)
    {
        input_sections.push(verified_setup::readme_inputs(target));
    }
    // A protected module has no `management_url` to list.
    let registered = registration.is_some() || protected;
    let setup_only = is_setup_only(stack, stack_settings);
    input_sections.push(readme_common_inputs(
        registered,
        setup_only,
        profile,
        stack_settings,
    ));
    if matches!(target.cloud_platform(), alien_core::Platform::Aws) {
        input_sections.push(readme_aws_inputs());
    }
    if matches!(target.cloud_platform(), alien_core::Platform::Gcp) {
        input_sections.push(readme_gcp_inputs(
            stack_has_resource_type(stack, RemoteStackManagement::RESOURCE_TYPE)
                || stack_has_resource_type(stack, RemoteBindings::RESOURCE_TYPE),
        ));
    }
    if matches!(target.cloud_platform(), alien_core::Platform::Azure) {
        input_sections.push(readme_azure_inputs(target));
    }
    if has_dynamic_aws_network_settings(stack_settings.network.as_ref())
        || has_dynamic_gcp_network_settings(stack_settings.network.as_ref())
    {
        input_sections.push(readme_network_inputs(
            target,
            // Not on a Kubernetes target: the sandbox is skipped there, so no connector exists
            // to demand subnets and the restriction would explain itself with a resource the
            // module does not contain.
            network_mode_names_subnets(stack, target),
            !target.is_kubernetes() && alien_core::sandbox_egress::has_sandbox_gateway(stack),
            crate::emitters::aws::network::selects_zones_for_machines(
                stack,
                target.is_kubernetes(),
            ),
        ));
    }
    if target.is_kubernetes() {
        input_sections.push(readme_kubernetes_inputs(
            target,
            registration.is_some(),
            registration.is_some_and(|r| r.destroy_guard),
            helm_install,
            product_remote_operator,
            requires_remote_operator_collector_token,
        ));
    }
    if !stack_inputs.is_empty() {
        input_sections.push(readme_stack_inputs(stack_inputs));
    }
    let kubernetes_operations = target
        .is_kubernetes()
        .then(|| {
            readme_kubernetes_operations(
                target,
                installs_helm_chart(registration.is_some(), helm_install.is_some()),
                erase_vault_helper,
            )
        })
        .unwrap_or_default();
    // The two things an Azure approver stops on — a preview API version and a validation check
    // turned off — documented in the artifact, not only in the source. Keyed off what was
    // emitted, not the platform: an AKS target is `Platform::Azure` but skips sandbox emission
    // entirely.
    let azure_sandbox_note = if emits_azapi_resource
        && stack
            .resources()
            .any(|(_, entry)| entry.config.resource_type() == alien_core::Sandbox::RESOURCE_TYPE)
    {
        "## The sandbox group\n\nThe sandbox group is created through the `azapi` provider at `Microsoft.App/sandboxGroups@2026-02-01-preview`, because the AzureRM provider has no typed resource for it. Being a preview API, its shape and regional availability can change.\n\nThat resource sets `schema_validation_enabled = false`: the `azapi` provider ships a bundled schema index that does not yet carry the type, so its client-side pre-check would reject a request ARM accepts. Azure Resource Manager still validates the request in full at apply.\n\nThe subscription must have the `Microsoft.App` resource provider registered before you apply:\n\n```bash\naz provider register --namespace Microsoft.App\n```\n\n`terraform destroy` removes the group, and removing it deletes every sandbox inside it.\n\n"
    } else {
        ""
    };
    let azure_identity_note = if target.cloud_platform() == alien_core::Platform::Azure
        && stack_settings.setup_management == alien_core::SetupManagement::Automatic
        && stack.resources().any(|(_, entry)| {
            matches!(
                entry.config.resource_type().as_ref(),
                "service-account" | "resource-access"
            )
        }) {
        "## Application identities\n\nSetup creates the declared application identities and their stack-level roles before registration. The management role can assign application roles only to these identities. Adding an identity or a role definition requires another setup run.\n\nAn automatic installation set up by an earlier version created these identities, their stack-level roles and the resource-access federated credential during provisioning, under ids this module does not use. Applying this module over it fails on the existing identities and credential. Reinstall such an installation instead of upgrading it in place.\n\n"
    } else {
        ""
    };
    let azure_kv_note = if emits_azure_kv_tables {
        "## KV tables\n\nKV tables are created through the `azapi` provider at `Microsoft.Storage/storageAccounts/tableServices/tables@2024-01-01`, the same Azure Resource Manager resource the runtime manages. Earlier packages declared them as `azurerm_storage_table`, whose table access-policy calls Azure Table storage now rejects with `415 Unsupported Media Type`, so those installations can no longer plan.\n\nTo upgrade such an installation, replace its package with this one and, before the next apply, move each table to its new address. This imports the same table, with its data, and forgets the old address; nothing in Azure changes:\n\n```bash\npython3 ./import-kv-tables.py          # print the moves\npython3 ./import-kv-tables.py --apply\n```\n\nSet `TF_CLI=tofu` for OpenTofu, pass `--module-address` when this module is wrapped, and pass `--var-file` (repeatable) for any variable files the configuration needs. The next plan then only updates `terraform_data.retention_inventory` to the new addresses. A table left tainted by a failed apply needs no `terraform untaint` first.\n\nIf you apply without moving the tables, nothing is deleted. OpenTofu fails on the 415 before changing anything. Terraform forgets the old addresses and then fails to create the tables because they exist; the helper then finds no old addresses, imports the tables the plan would create instead, and the next apply succeeds.\n\n"
    } else {
        ""
    };
    let verify_note = if protected && target == TerraformTarget::Gcp {
        "## Verifying\n\nTo check this module against the vendor's signed release, run the deploy CLI's `verify --terraform <module-dir> --platform gcp --prefix <resource_prefix> --project <project>`. It reads the install's signing state with your own credentials. The ledger secret `signed-<resource_prefix>-state` needs `roles/secretmanager.secretAccessor` on that one secret, which Viewer roles don't include. Grant it to the identity that verifies:\n\n```bash\ngcloud secrets add-iam-policy-binding signed-<resource_prefix>-state --project=<project> --member=<principal> --role=roles/secretmanager.secretAccessor\n```\n\n"
    } else {
        ""
    };
    let inputs = input_sections.join("\n\n");
    format!(
        "# Deployment setup - {display_name}\n\n\
Target: `{target}`.\n\n\
This module creates setup-owned infrastructure, grants the management access needed after setup, and prepares deployment registration metadata. Review the generated `.tf` files before applying; each resource file maps to one setup resource.\n\n\
{resource_inventory}## Inputs\n\n\
{inputs}\n\n\
{azure_sandbox_note}{azure_identity_note}{azure_kv_note}## Run\n\n\
Use your organization's normal backend and approval workflow. A typical local review looks like:\n\n\
```bash\n{required_env}\nterraform init\nterraform validate\nterraform plan -out=tfplan\nterraform apply tfplan\n```\n{runtime_sandbox_note}\n\
## Registration\n\n\
{registration_note}\n\
{verify_note}## Outputs\n\n\
- `deployment_management_config`: management endpoint and credential-boundary metadata.\n\
- `deployment_stack_settings`: deployment settings JSON assembled from typed variables, package defaults, and advanced-setting overlays.\n\
- `deployment_resources`: setup-owned resource metadata handed to the deployment runtime.\n\
- `deployment_input_values`: deployer input values JSON, emitted only when the stack declares deployer inputs.\n\
- `deployment_id`: emitted only when Terraform performs registration.\
{kubernetes_operations}",
        display_name = display_name,
        target = target.name(),
        inputs = inputs,
        required_env = required_env,
        runtime_sandbox_note = runtime_sandbox_note,
        registration_note = registration_note,
        verify_note = verify_note,
        kubernetes_operations = kubernetes_operations,
        azure_sandbox_note = azure_sandbox_note,
        azure_identity_note = azure_identity_note,
        azure_kv_note = azure_kv_note
    )
}

/// An automatic module grants ongoing infrastructure management. Registration accepts it only
/// with the token of an own-environment installation; a customer setup link token is refused.
const AUTOMATIC_TOKEN_DESCRIPTION: &str = "Install token of your own environment's installation. This module grants ongoing infrastructure management, so a customer setup link token cannot register it.";

fn readme_required_inputs(deployment_name_default: Option<&str>, automatic: bool) -> String {
    let token = if automatic {
        "install token from your own environment's setup instructions. This module grants ongoing infrastructure management, so only that installation's token can register it: a customer setup link token is refused. Install a customer's environment with the customer setup module instead."
    } else {
        "install token from the setup page."
    };
    let token = format!(
        "{token} Terraform reads the token on every plan, apply and destroy and does not write it to state; a saved plan file (`-out`) does contain it. Install tokens expire, so use a current one from the setup page. Applying this version over an existing installation updates its registration in place."
    );
    match deployment_name_default {
        Some(default) => format!(
            "Required:\n\n- `token`: {token}\n- `management_url`: management endpoint this deployment registers with. The generated installation snippet supplies it.\n- `name`: optional deployment name: lowercase letters, numbers, and single hyphens. Defaults to `{default}`."
        ),
        None => "Required:\n\n- `name`: deployment name to include in the registration metadata: lowercase letters, numbers, and single hyphens.".to_string(),
    }
}

/// Optional inputs. `management_url` is listed here only for modules without registration;
/// a self-registering module lists it as required.
fn readme_common_inputs(
    registered: bool,
    setup_only: bool,
    profile: alien_core::SetupConfigurationProfile,
    settings: &StackSettings,
) -> String {
    let resource_prefix =
        "- `resource_prefix`: stable physical-name prefix. Leave empty to generate one.";
    let management_url = |line: &'static str| (!registered).then_some(line);
    if setup_only {
        let lines = [
            Some(resource_prefix),
            management_url(
                "- `management_url`: management endpoint used to register this deployment. The generated installation snippet supplies the endpoint selected for the deployment target.",
            ),
        ];
        return format!(
            "Common optional settings:\n\n{}",
            lines.into_iter().flatten().collect::<Vec<_>>().join("\n")
        );
    }
    if profile == alien_core::SetupConfigurationProfile::Standard {
        let lines = [
            Some(resource_prefix),
            management_url("- `management_url`: management endpoint for registration."),
            Some("- `deployment_model`: `push` or `pull`."),
        ];
        return format!(
            "Standard configuration exposes compute, network, endpoint access, and application inputs.\n\nOperational defaults: updates `{}`, telemetry `{}`, heartbeats `{}`. Use the Advanced package to customize these settings.\n\n{}",
            updates_mode(settings.updates),
            telemetry_mode(settings.telemetry),
            heartbeats_mode(settings.heartbeats),
            lines.into_iter().flatten().collect::<Vec<_>>().join("\n")
        );
    }
    let lines = [
        Some(resource_prefix),
        management_url(
            "- `management_url`: optional management endpoint used by pull-style runtimes.",
        ),
        Some("- `deployment_model`: `push` or `pull`."),
        Some("- `updates_mode`: `auto` or `approval-required`."),
        Some("- `telemetry_mode`: `off`, `auto`, or `approval-required`."),
        Some("- `heartbeats_mode`: `off` or `on`."),
        Some(
            "- `advanced_settings_json`: complete advanced deployment settings JSON. Most installs should keep the generated default.",
        ),
        Some(
            "- `advanced_settings_overlay_json`: partial advanced settings merged over package defaults. Compute merges per pool and per container: an entry here replaces that entry, and the others keep their generated defaults.",
        ),
    ];
    format!(
        "Common optional settings:\n\n{}",
        lines.into_iter().flatten().collect::<Vec<_>>().join("\n")
    )
}

fn readme_stack_inputs(inputs: &[StackInputDefinition]) -> String {
    let mut lines = vec!["Application inputs:".to_string()];
    for input in inputs {
        let required = if input.required {
            "required"
        } else {
            "optional"
        };
        lines.push(format!(
            "- `{}`: {} ({required}). {}",
            terraform_stack_input_variable_name(input),
            input.label,
            input.description
        ));
    }
    lines.join("\n")
}

fn readme_aws_inputs() -> String {
    "AWS settings:\n\n- `aws_region`: AWS region used by the provider.\n- `managing_role_arn`: management identity allowed to assume setup-created roles.\n- `managing_account_id`: account that hosts application container images. Empty disables scoped cross-account image-pull grants.".to_string()
}

fn readme_gcp_inputs(needs_federation: bool) -> String {
    let federation = if needs_federation {
        "\n- `deployment_id`: immutable deployment ID reserved before setup.\n- `managing_oidc_issuer` and `managing_oidc_subject`: exact management identity trusted by the customer-owned pool."
    } else {
        ""
    };
    format!(
        "GCP settings:\n\n- `gcp_project`: target GCP project ID.\n- `gcp_region`: target GCP region.\n- `managing_service_account_email`: management service account metadata.{federation}\n- `gcp_manage_custom_roles`: whether this module creates project custom roles.\n- `gcp_custom_role_prefix`: custom role ID prefix when roles are managed outside this module."
    )
}

fn readme_azure_inputs(target: TerraformTarget) -> String {
    let tenant = if target == TerraformTarget::Aks {
        "\n- `azure_tenant_id`: tenant ID for target AKS Kubernetes API identities."
    } else {
        ""
    };
    format!(
        "Azure settings:\n\n- `azure_subscription_id`: target subscription ID.\n- `azure_location`: Azure location.\n- `azure_resource_group_name`: target resource group name.{tenant}\n- `azure_managing_tenant_id`, `azure_oidc_issuer`, `azure_oidc_subject`: management identity trust settings when this setup grants Azure management access."
    )
}

/// The README's network section, which has to name the same modes `variables.tf` accepts.
///
/// An installer reads this and picks a value; documenting one the module refuses at plan makes
/// the package contradict itself.
fn readme_network_inputs(
    target: TerraformTarget,
    needs_named_subnets: bool,
    needs_gateway_subnets: bool,
    selects_zones_for_machines: bool,
) -> String {
    let machine_zones = if selects_zones_for_machines {
        "\n- `select_zones_for_machines`: used with `create-new`. Set it to `true` for a new install, so its subnets use only zones that offer the machine types it names. A pool that picks its machine automatically adds no constraint. The identity running Terraform then needs `ec2:DescribeInstanceTypeOfferings`."
    } else {
        ""
    };
    match target.cloud_platform() {
        alien_core::Platform::Aws if needs_gateway_subnets => format!("Network settings:\n\n- `network_mode`: `create-new` or `use-existing`. Sandboxes require explicit subnet IDs, so the default network is not offered.\n- `vpc_cidr`, `availability_zones`: used with `create-new`; use at least two availability zones.{machine_zones}\n- `vpc_id`, `public_subnet_ids`, `private_subnet_ids`, `security_group_ids`: used with `use-existing`.\n- `sandbox_subnet_ids`: dedicated connector subnets in at least two zones, with only local VPC routes and no IPv6 CIDRs. Required with `use-existing`. Setup reads each effective route table, including the main table, and rejects any non-local route.\n- `sandbox_gateway_subnet_ids`: dedicated gateway subnets in at least two zones. Required with `use-existing` when the sandbox gateway is enabled; gateway and workload subnets must use the same NAT gateway. Gateway subnets may have only local routes and that NAT default route.\n\nThe gateway Container owns its internal load balancer and enforces internet-only egress. Sandbox setup creates the isolated connector network."),
        alien_core::Platform::Aws if needs_named_subnets => format!("Network settings:\n\n- `network_mode`: `create-new` or `use-existing`. Private resources require explicit subnet IDs, so the default network is not offered.\n- `vpc_cidr`, `availability_zones`: used with `create-new`.{machine_zones}\n- `vpc_id`, `public_subnet_ids`, `private_subnet_ids`, `security_group_ids`: required with `use-existing`."),
        alien_core::Platform::Aws => format!("Network settings:\n\n- `network_mode`: `create-new`, `use-existing`, or `use-default`.\n- `vpc_cidr`, `availability_zones`: used with `create-new`.{machine_zones}\n- `vpc_id`, `public_subnet_ids`, `private_subnet_ids`, `security_group_ids`: required with `use-existing`."),
        alien_core::Platform::Gcp => "Network settings:\n\n- `network_mode`: `create-new`, `use-existing`, or `use-default`.\n- `network_cidr`, `availability_zones`: used with `create-new`.\n- `network_name`, `subnet_name`, `network_region`: required with `use-existing`.".to_string(),
        _ => String::new(),
    }
}

fn readme_kubernetes_inputs(
    target: TerraformTarget,
    has_registration: bool,
    destroy_guard: bool,
    helm_install: Option<&TerraformHelmInstall>,
    product_remote_operator: bool,
    requires_remote_operator_collector_token: bool,
) -> String {
    let cluster_name = match target {
        TerraformTarget::Eks => {
            "\n- `eks_cluster_name`: existing EKS cluster name when `kubernetes_cluster_mode = \"existing\"`."
        }
        TerraformTarget::Gke => {
            "\n- `gke_cluster_name`, `gke_cluster_location`: existing GKE cluster when `kubernetes_cluster_mode = \"existing\"`."
        }
        TerraformTarget::Aks => {
            "\n- `aks_cluster_name`, `aks_cluster_resource_group_name`: existing AKS cluster when `kubernetes_cluster_mode = \"existing\"`."
        }
        _ => "",
    };
    let guard_note = " If the deployment still has retained data, `terraform destroy` stops first, before removing anything, and names the order to follow. First delete the deployment and wait until its status is `teardown-required`, `retention-required` or `deleted`; this removes the data the runtime owns, erased or kept as you chose. The delete needs the Operator running, so with `helm_install_enabled = false` uninstall the chart only after that status. Data this setup owns stays protected from `terraform destroy`: when this README has a section on retaining setup data during uninstall, detach that data as it describes, then run `terraform destroy` again (after the chart is uninstalled, when you installed it yourself), and erase the detached data afterwards by its recorded IDs if you chose to erase it. A setup installed from an older module needs one `terraform apply` with this module before it has that protection; until then destroy removes the Helm release first and can stop on retained data after the Operator is gone; if destroy was run first, see \"If you uninstalled the chart before the delete finished\" in the Destroy Order section.";
    let helm = if installs_helm_chart(has_registration, helm_install.is_some()) {
        if product_remote_operator {
            let collector_token_requirement = if requires_remote_operator_collector_token {
                "`remote_operator_collector_token` is required before Terraform can create or update the enabled Remote Operator credentials Secret because this chart includes log collection."
            } else {
                "Supply `remote_operator_collector_token` only when the product chart includes log collection."
            };
            format!(
                "\n- `helm_install_enabled`: set to `false` to use Terraform only for infrastructure and install the Helm chart separately. Write the values Terraform would have used with `terraform output -raw helm_values > values.yaml` (the output is sensitive) and install the chart with `-f values.yaml`. A separately managed Helm release can keep its Remote Operator identity without blocking later infrastructure-only applies. Once Terraform has enabled the embedded Remote Operator, keep this and `remote_operator_enabled` set to `true` until explicit retirement with `terraform destroy`; disabling it in place is unsupported.\n- `helm_release_name`, `helm_chart`: exact product release and chart reference. Terraform pins the namespace and release name in its state when it first manages Remote Operator, preventing an in-place move from abandoning the retained identity. Terraform retains only the newest Helm revision so a pre-guard historical rollback target cannot survive first enable.\n- `remote_operator_enabled`: set to `true` only with `remote_operator_sync_token` and `remote_operator_encryption_key` from a separate Remote Operator setup registration. {collector_token_requirement} Never reuse the product deployment token; the two controllers must have distinct deployment identities. Terraform stores these credentials in a separate Kubernetes Secret before enabling the Remote workload. Retained prepared/completed identity records keep that Secret present during a rejected disable attempt. Keep the credentials required by the chart populated until `terraform destroy`; generated variable files already persist them. First apply the module once with Remote Operator disabled. On first enable, arm the state latch with `terraform apply -replace=terraform_data.remote_operator_ownership` while both enable flags and the final namespace/release are set. Never replace that state resource after it is armed.\n- `remote_operator_encryption_key`: establishes the durable Operator identity on first enable. Terraform ignores later in-place changes to this Secret field; changing the input cannot silently replace the installed identity. Retire the installation instead of replacing this key.\n- `remote_operator_bootstrap_identity`: every release must first apply the chart with `remote_operator_enabled = false`; this records a guard-capable Kubernetes history revision and prunes older rollback targets. Then set this to `true`, arm the state latch as described above, and enable the Operator for one apply before setting it back to `false`. The Helm resource is atomic, and an Operator that never opens its durable identity cannot mark initialization complete. If an enabled upgrade fails after identity initialization, atomic rollback preserves the disabled release so `terraform destroy` can run its exact cleanup hook.\n- `remote_operator_sync_token_revision`: starts at `0`; increment it with every sync-token rotation and apply the new token and revision together. This is a rollout marker, not an anti-rollback store: stale Terraform input can restore an older token and revision, so protect the authoritative variable state with the same controls as the credential. Terraform separately derives the collector rollout marker from `remote_operator_collector_token`, so changing only that token restarts collector pods without coupling it to the sync-token revision.\n- `kubernetes_namespace_create`: defaults to `false`, which is safe for `default`, another existing namespace, and upgrades of older modules. Set it to `true` only for a non-default namespace that does not exist and that Terraform should own. `terraform destroy` permanently retires the setup: Helm first deletes this release's exact identity records and identity PVC, then Terraform removes the release, credentials Secret, state latch, setup registration, and any Terraform-owned namespace. The shared access-request CRD remains available to other releases."
            )
        } else {
            "\n- `helm_install_enabled`: set to `false` to use Terraform only for infrastructure and install the Helm chart separately. Write the values Terraform would have used with `terraform output -raw helm_values > values.yaml` (the output is sensitive) and install the chart with `-f values.yaml`.\n- `helm_release_name`, `helm_chart`: Helm release and chart reference used when Terraform installs the Operator chart. On `terraform destroy`, Terraform uninstalls this Helm release before removing the setup registration.".to_string()
        }
    } else {
        String::new()
    };
    let helm = if destroy_guard && !helm.is_empty() {
        format!("{helm}{guard_note}")
    } else {
        helm
    };
    let exposure = if target == TerraformTarget::Eks {
        "\n- `custom_domain_name`, `custom_domain_certificate_arn`: optional EKS public route hostname and ACM certificate ARN. Leave empty to use the generated load balancer hostname."
    } else {
        ""
    };
    format!(
        "Kubernetes settings:\n\n- `kubernetes_cluster_mode`: `create` or `existing`.\n- `kubernetes_namespace`: namespace for runtime resources.{cluster_name}{exposure}{helm}"
    )
}

fn readme_kubernetes_operations(
    target: TerraformTarget,
    helm_values_output: bool,
    erase_vault_helper: bool,
) -> String {
    match target {
        TerraformTarget::Eks => format!(
            "{}{}",
            "\n\n## Kubernetes Operations\n\nBefore inspecting the cluster, verify that your AWS CLI points at the target account, not the management account:\n\n```bash\nAWS_PROFILE=<target-profile> aws sts get-caller-identity\nterraform output kubernetes_update_kubeconfig_command\nAWS_PROFILE=<target-profile> aws eks update-kubeconfig --region $(terraform output -raw deployment_region) --name $(terraform output -raw kubernetes_kube_context) --alias $(terraform output -raw kubernetes_kube_context)\nkubectl --context $(terraform output -raw kubernetes_kube_context) -n $(terraform output -raw kubernetes_namespace) get pods,pvc,svc,ingress,events\n```\n\nTreat live `kubectl patch` changes as diagnostics only. Durable fixes belong in the generated package, Helm values, or deployment configuration.",
            readme_kubernetes_destroy_order(helm_values_output, erase_vault_helper),
        ),
        TerraformTarget::Gke | TerraformTarget::Aks => {
            readme_kubernetes_destroy_order(helm_values_output, erase_vault_helper)
        }
        _ => String::new(),
    }
}

/// Whether the module registers the deployment and installs the Helm chart. It adds the
/// `helm_install_enabled` input and the `helm_values` output exactly then.
fn installs_helm_chart(has_registration: bool, has_helm_install: bool) -> bool {
    has_registration && has_helm_install
}

fn readme_kubernetes_destroy_order(helm_values_output: bool, erase_vault_helper: bool) -> String {
    let recover_step_2 = if helm_values_output {
        "Install the chart again with the values from `terraform output -raw helm_values` (the output is sensitive) and `--set management.enrollmentCode=<code> --set management.audience=<audience>`. If those values set `management.token`, add `--set-string management.token=`. If they set `management.enrollmentCodeSecret.name`, add `--set-string management.enrollmentCodeSecret.name=`. The chart refuses either one next to a new code. Run this `helm` command yourself, also when Terraform installs the chart (`helm_install_enabled = true`)."
    } else {
        "Install the chart again with the same values you used for the original install, plus `--set management.enrollmentCode=<code> --set management.audience=<audience>`. If those values set `management.token`, add `--set-string management.token=`. If they set `management.enrollmentCodeSecret.name`, add `--set-string management.enrollmentCodeSecret.name=`. The chart refuses either one next to a new code."
    };
    let (erase_hint, erase_step, helm_step, destroy_step) = if erase_vault_helper {
        (
            " If you chose to erase data, run `erase-vault-data.py` after the delete finishes and before `terraform destroy` (see the vault values section of this README).",
            "2. If you chose to erase data, run `erase-vault-data.py` after the delete finishes and before `terraform destroy`: preview first, then `--confirm` (see the vault values section of this README).\n",
            "3. Uninstall the Helm release yourself and confirm the cleanup job completed. Terraform cannot clean runtime Kubernetes objects for a Helm release it did not install.\n",
            "4. Run `terraform destroy`.",
        )
    } else {
        (
            "",
            "",
            "2. Uninstall the Helm release yourself and confirm the cleanup job completed. Terraform cannot clean runtime Kubernetes objects for a Helm release it did not install.\n",
            "3. Run `terraform destroy`.",
        )
    };
    let (install_branch, steps_intro) = if helm_values_output {
        (
            format!("If `helm_install_enabled = true`, delete the deployment first and wait until its status is `teardown-required`, `retention-required` or `deleted`. Then run `terraform destroy`. It uninstalls the Operator Helm release first. The chart's pre-delete cleanup job removes runtime Kubernetes objects, then Terraform removes the setup registration and infrastructure. If the deployment still has retained data, `terraform destroy` can stop first and name this order; it removes nothing when it stops.{erase_hint}\n\n"),
            "If `helm_install_enabled = false`, follow these steps in order:\n\n".to_string(),
        )
    } else {
        (
            String::new(),
            "Follow these steps in order:\n\n".to_string(),
        )
    };
    format!("\n\n## Destroy Order\n\nDeleting the deployment needs the Operator running: the Operator removes the runtime resources. Never uninstall the Operator Helm release before the deployment reaches `teardown-required`, `retention-required` or `deleted`, or the delete stays `delete-pending` and cannot finish.\n\n{install_branch}{steps_intro}1. Delete the deployment and wait until its status is `teardown-required`, `retention-required` or `deleted`.\n{erase_step}{helm_step}{destroy_step}\n\nIf you uninstalled the chart before the delete finished, the deployment stays `delete-pending`, because no Operator is running to finish it. To recover:\n\n1. Ask your vendor for a new enrollment code for the deployment and the manager audience that comes with it. The code works once and expires after one hour.\n2. {recover_step_2}\n3. Wait until the Operator enrolls, finishes the delete and the status is `teardown-required`, `retention-required` or `deleted`. The new code replaces the old Operator identity, so an Operator that is still running stops working.\n4. Continue in the order above: `helm uninstall`, then the retained data detach if this README has that section, then `terraform destroy`.")
}

/// The marker in the Ids this package gives each notifying bucket's queue configurations,
/// by `aws_s3_bucket_notification` address: `<prefix><marker><n>`.
fn setup_notification_markers(
    stack: &Stack,
    labels: &IndexMap<String, String>,
) -> BTreeMap<String, String> {
    stack
        .resources()
        .filter_map(|(id, entry)| {
            let storage = entry.config.downcast_ref::<alien_core::Storage>()?;
            let label = labels.get(id)?;
            (!storage.notifications.is_empty()).then(|| {
                (
                    format!("aws_s3_bucket_notification.{label}_notifications"),
                    alien_core::storage_notifications::aws_notification_id_prefix("", id),
                )
            })
        })
        .collect()
}

/// The upgrade helper that moves `azurerm_storage_table` KV tables to `azapi_resource`, pinned
/// to the API version the table resource declares.
fn import_kv_tables_helper() -> Result<String> {
    let helper = include_str!("templates/import-kv-tables.py");
    let placeholder = "__TABLE_API_VERSION__";
    if helper.matches(placeholder).count() != 1 {
        return Err(AlienError::new(ErrorData::GenericError {
            message: "The KV table import helper template lost its API version placeholder".into(),
        }));
    }
    Ok(helper.replacen(
        placeholder,
        crate::emitters::azure::kv::TABLE_API_VERSION,
        1,
    ))
}

/// The README section for the erase helper. On Azure the Key Vault is retained setup data and the
/// helper never deletes it; it deletes (and, without purge protection, purges) the secrets in it.
fn erase_vault_data_readme(target: TerraformTarget) -> String {
    let (store, cloud, cli, scope, account, checked) = match target {
        TerraformTarget::Gke => (
            "GCP Secret Manager",
            "GCP",
            "`gcloud`",
            "--project <project>",
            "project and account",
            "GCP project",
        ),
        TerraformTarget::Eks => (
            "AWS SSM Parameter Store",
            "AWS",
            "`aws`",
            "--region <region>",
            "account",
            "AWS account and region",
        ),
        _ => return include_str!("templates/erase-vault-data-azure.md").to_string(),
    };
    include_str!("templates/erase-vault-data.md")
        .replace("{{STORE}}", store)
        .replace("{{CLOUD}}", cloud)
        .replace("{{CLI}}", cli)
        .replace("{{SCOPE}}", scope)
        .replace("{{ACCOUNT}}", account)
        .replace("{{CHECKED}}", checked)
}

/// `erase-vault-data.json`: what the erase helper may touch. Only the vaults this module sets up,
/// by id; the helper adds the installed resource prefix to get each vault's name prefix. On Azure
/// each vault is its own Key Vault, so the file also records the exact Terraform address of it.
fn erase_vault_data_config(target: TerraformTarget, vaults: &[(String, String)]) -> Result<String> {
    let cloud = match target {
        TerraformTarget::Gke => "gcp",
        TerraformTarget::Eks => "aws",
        _ => "azure",
    };
    let vault_ids: Vec<&String> = vaults
        .iter()
        .map(|(id, _)| id)
        .filter(|id| id.as_str() != alien_core::DEPLOYER_SECRETS_VAULT_ID)
        .collect();
    let mut config = serde_json::json!({
        "version": 1,
        "cloud": cloud,
        "vault_ids": vault_ids,
        "deployer_secrets_vault_id": alien_core::DEPLOYER_SECRETS_VAULT_ID,
    });
    if cloud == "azure" {
        config["azure_key_vaults"] = vaults
            .iter()
            .map(|(id, label)| (id.clone(), format!("azurerm_key_vault.{label}").into()))
            .collect::<serde_json::Map<String, serde_json::Value>>()
            .into();
    }
    serde_json::to_string_pretty(&config)
        .into_alien_error()
        .context(ErrorData::GenericError {
            message: "Could not serialize the erase helper configuration".into(),
        })
}

/// The retention helper. Packages that retain an S3 bucket notification also remove the
/// entries setup wrote before detaching it; every other package keeps the helper unchanged.
fn retain_data_helper(
    retained_data_addresses: &[String],
    markers: &BTreeMap<String, String>,
) -> Result<String> {
    let helper = include_str!("templates/retain-data.py");
    if !retained_data_addresses
        .iter()
        .any(|address| address.starts_with("aws_s3_bucket_notification."))
    {
        return Ok(helper.to_string());
    }
    let (definition, call) = (
        "\ndef main():\n",
        "    protect_dynamodb_ttl(state, selected)\n",
    );
    if helper.matches(definition).count() != 1 || helper.matches(call).count() != 1 {
        return Err(AlienError::new(ErrorData::GenericError {
            message: "The retention helper template lost its notification hook points".into(),
        }));
    }
    Ok(helper
        .replacen(
            definition,
            &format!(
                "\nSETUP_NOTIFICATION_ID_MARKERS = {}\n\n\n{}def main():\n",
                serde_json::to_string(markers).into_alien_error().context(
                    ErrorData::GenericError {
                        message: "Could not serialize notification Id markers".into(),
                    }
                )?,
                include_str!("templates/retain-data-s3-notifications.py")
            ),
            1,
        )
        .replacen(
            call,
            &format!("{call}    remove_setup_notification_rules(state, selected)\n"),
            1,
        ))
}

#[cfg(test)]
mod tests {
    /// Every type the Operator's preflight requires as an external binding on Kubernetes must be
    /// one the module hands the chart; otherwise the first release fails after Terraform succeeds.
    #[test]
    fn chart_bound_types_cover_the_kubernetes_preflight_required_types() {
        for required in alien_preflights::deployment_prerequisites::external_binding_required_types(
            alien_core::Platform::Kubernetes,
        ) {
            assert!(
                super::CHART_BOUND_TYPES.contains(required),
                "the preflight requires an external '{required}' binding on Kubernetes, but \
                 the generator does not put '{required}' resources in the chart's infrastructure values"
            );
        }
    }

    /// Each file the generator names, besides one per resource, is one an extension can't take
    /// the name of: an extension's Terraform modifier writes `<extension>.tf` beside them.
    #[test]
    fn extension_names_cannot_take_a_file_the_module_writes() {
        let source = include_str!("generator.rs");
        let code = &source[..source.find("#[cfg(test)]\nmod tests {").unwrap()];
        let mut stems = Vec::new();
        for line in code
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
        {
            for literal in line.split('"').skip(1).step_by(2) {
                if let Some(stem) = literal.strip_suffix(".tf") {
                    if !stem.is_empty() && !stem.contains(['{', '}', '/', ' ']) {
                        stems.push(stem.to_string());
                    }
                }
            }
        }
        assert!(stems.len() >= 10, "{stems:?}");
        for stem in stems {
            assert!(
                alien_core::TERRAFORM_MODULE_FILE_STEMS.contains(&stem.as_str()),
                "`{stem}.tf` is missing from alien_core::TERRAFORM_MODULE_FILE_STEMS"
            );
        }
    }

    /// CI serves these providers from a mirror that falls back to the registry only for providers
    /// it doesn't list, so a constraint changed here without the script would break CI's inits.
    #[test]
    fn provider_mirror_matches_generator_requirements() {
        let script = include_str!("../../../scripts/terraform-provider-mirror.sh");
        let mirrored: Vec<String> = script
            .lines()
            .filter(|line| line.contains("source = ") && line.contains("version = "))
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        let expected: Vec<String> = PROVIDER_REQUIREMENTS
            .iter()
            .map(|(name, source, version)| {
                format!("{name} = {{ source = \"{source}\", version = \"{version}\" }}")
            })
            .collect();
        assert_eq!(mirrored, expected);
    }

    use super::*;
    use alien_core::{Queue, RemoteStackManagement, ResourceLifecycle, ResourceRef};

    #[test]
    fn eks_rejects_base_domains_it_cannot_route() {
        let registry = TfRegistry::built_in();
        let error = generate_terraform_module(
            &Stack::new("app".into()).build(),
            TerraformTarget::Eks,
            TerraformOptions {
                setup_identity: None,
                pins: alien_core::SetupPins::compiled_in(),
                registry: &registry,
                display_name: None,
                stack_settings: StackSettings {
                    kubernetes: Some(KubernetesSettings {
                        cluster: None,
                        exposure: Some(KubernetesExposureSettings::CustomBaseDomain {
                            base_domain: "app.example.com".into(),
                            route: alien_core::KubernetesRouteProfile::Ingress(Default::default()),
                            certificate: KubernetesCertificateMode::None,
                        }),
                    }),
                    ..Default::default()
                },
                registration: None,
                helm_install: None,
                supported_aws_regions: Vec::new(),
            },
        )
        .expect_err("base-domain routing must not silently become generated hostnames");
        assert!(error.to_string().contains("customBaseDomain"));
    }

    #[test]
    fn eks_kubernetes_and_helm_provider_auth_validate() {
        // Exercise the actual provider schemas. The Kubernetes provider requires
        // `exec { ... }`, while Helm 3 requires `kubernetes = { exec = { ... } }`.
        let files = IndexMap::from([
            (
                "versions.tf".to_string(),
                render_body(versions_body(
                    TerraformTarget::Eks,
                    None,
                    false,
                    true,
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                ))
                .expect("versions should render"),
            ),
            (
                "providers.tf".to_string(),
                render_body(providers_body(
                    TerraformTarget::Eks,
                    None,
                    true,
                    true,
                    false,
                    false,
                    false,
                ))
                .expect("providers should render"),
            ),
            (
                "inputs.tf".to_string(),
                r#"variable "aws_region" { type = string }
data "aws_eks_cluster" "target" { name = "validation-only" }
"#
                .to_string(),
            ),
        ]);
        crate::test_utils::terraform_validate(&files)
            .assert_ok("EKS Kubernetes and Helm provider authentication");
    }

    fn product_registration() -> TerraformRegistration {
        TerraformRegistration {
            provider_name: "acme_app".to_string(),
            provider_source: "pkg.example.test/acme/app".to_string(),
            provider_version: "1.0.0".to_string(),
            resource_type: "deployment".to_string(),
            release_id: Some("product-test".to_string()),
            setup_target: "kubernetes".to_string(),
            setup_fingerprint: "product-test".to_string(),
            setup_fingerprint_version: 1,
            destroy_guard: false,
        }
    }

    fn product_module(requires_remote_operator_collector_token: bool) -> ModuleFiles {
        let registry = TfRegistry::built_in();
        generate_product_terraform_module(
            &Stack::new("product-terraform-test".to_string()).build(),
            TerraformTarget::Eks,
            TerraformOptions {
                setup_identity: None,
                pins: alien_core::SetupPins::compiled_in(),
                display_name: None,
                registry: &registry,
                stack_settings: StackSettings::default(),
                registration: Some(product_registration()),
                helm_install: Some(TerraformHelmInstall {
                    chart_ref: "oci://pkg.example.test/acme/app/helm".to_string(),
                    release_name: "product-test".to_string(),
                }),
                supported_aws_regions: Vec::new(),
            },
            requires_remote_operator_collector_token,
        )
        .expect("product module should render")
    }

    fn compact(contents: &str) -> String {
        contents.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn block_has_depends_on(block: &Block) -> bool {
        block.body.0.iter().any(|structure| {
            matches!(
                structure,
                Structure::Attribute(attribute) if attribute.key.as_str() == "depends_on"
            )
        })
    }

    struct VersionedStorageEmitter;

    impl crate::TfEmitter for VersionedStorageEmitter {
        fn emit(&self, ctx: &EmitContext<'_>) -> Result<TfFragment> {
            let mut fragment = crate::emitters::aws::storage::AwsStorageEmitter.emit(ctx)?;
            let mut overlay = TfFragment::default();
            overlay.minimum_setup_import_format_version = 3;
            fragment.extend(overlay);
            fragment.extend(TfFragment::default());
            Ok(fragment)
        }

        fn emit_import_ref(&self, ctx: &EmitContext<'_>) -> Result<Expression> {
            crate::emitters::aws::storage::AwsStorageEmitter.emit_import_ref(ctx)
        }
    }

    #[test]
    fn extension_reader_requirement_reaches_registration_and_outputs() {
        let stack = Stack::new("test".to_string())
            .add(
                alien_core::Storage::new("assets".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        for product in [false, true] {
            for extended in [false, true] {
                let mut registry = TfRegistry::built_in();
                if extended {
                    registry.register(
                        alien_core::Storage::RESOURCE_TYPE,
                        alien_core::Platform::Aws,
                        VersionedStorageEmitter,
                    );
                }
                let module = generate_terraform_module(
                    &stack,
                    TerraformTarget::Aws,
                    TerraformOptions {
                        setup_identity: None,
                        pins: alien_core::SetupPins::compiled_in(),
                        display_name: None,
                        registry: &registry,
                        stack_settings: StackSettings::default(),
                        registration: product.then(product_registration),
                        helm_install: None,
                        supported_aws_regions: Vec::new(),
                    },
                )
                .unwrap();
                let expected = Expression::Number(if extended { 3 } else { 1 }.into());
                let outputs: Body = hcl::from_str(module.get("outputs.tf").unwrap()).unwrap();
                let output = outputs
                    .blocks()
                    .find(|block| {
                        block.labels.first().map(|label| label.as_str())
                            == Some("deployment_setup_import_format_version")
                    })
                    .unwrap();
                assert_eq!(
                    output
                        .body
                        .attributes()
                        .find(|attr| attr.key.as_str() == "value")
                        .unwrap()
                        .expr,
                    expected
                );
                let registration: Body =
                    hcl::from_str(module.get("registration.tf").unwrap()).unwrap();
                let resource = registration
                    .blocks()
                    .find(|block| block.identifier.as_str() == "resource")
                    .unwrap();
                if product {
                    assert_eq!(
                        resource
                            .body
                            .attributes()
                            .find(|attr| attr.key.as_str() == "setup_import_format_version")
                            .unwrap()
                            .expr,
                        expected
                    );
                } else {
                    let Expression::Object(values) = &resource
                        .body
                        .attributes()
                        .find(|attr| attr.key.as_str() == "input")
                        .unwrap()
                        .expr
                    else {
                        panic!("setup input must be an object")
                    };
                    let value = values
                        .iter()
                        .find(|(key, _)| {
                            key.to_string().trim_matches('"') == "setup_import_format_version"
                        })
                        .unwrap()
                        .1;
                    assert_eq!(value, &expected);
                }
            }
        }
    }

    #[test]
    fn registration_uses_configured_provider_identity() {
        let registration = TerraformRegistration {
            provider_name: "example_app".to_string(),
            provider_source: "registry.example.com/acme/example-app".to_string(),
            provider_version: "1.0.2".to_string(),
            resource_type: "deployment".to_string(),
            release_id: Some("rel-test".to_string()),
            setup_target: "aws".to_string(),
            setup_fingerprint: "fp-test".to_string(),
            setup_fingerprint_version: 1,
            destroy_guard: false,
        };

        let versions = render_body(versions_body(
            TerraformTarget::Aws,
            Some(&registration),
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        ))
        .expect("versions render");
        assert!(versions.contains("example_app ="));
        assert!(versions.contains("registry.example.com/acme/example-app"));

        let registration_body = render_body(
            registration_body(
                TerraformTarget::Aws,
                1,
                alien_core::SetupManagement::Manual,
                Some(&registration),
                Some(&registration.setup_identity()),
                false,
                &[],
                Expression::Object(Default::default()),
            )
            .expect("registration body"),
        )
        .expect("registration render");
        assert!(registration_body.contains("resource \"example_app_deployment\" \"this\""));
        assert!(registration_body.contains(
            "management_config = jsondecode(jsonencode(local.deployment_management_config))"
        ));
        assert!(registration_body
            .contains("stack_settings = jsondecode(jsonencode(local.deployment_settings))"));
        // Resource arguments are kept in Terraform state; the install token is
        // given to the provider instead, whose configuration never is.
        // The module's precondition may read `var.token`; conditions are not
        // kept in state. No resource argument carries it.
        let parsed = hcl::parse(&registration_body).expect("registration parses");
        assert!(
            parsed.blocks().all(|block| block
                .body()
                .attributes()
                .all(|attribute| attribute.key() != "token")),
            "{registration_body}"
        );
        let providers = hcl::parse(
            &render_body(providers_body(
                TerraformTarget::Aws,
                Some(&registration),
                false,
                false,
                false,
                false,
                false,
            ))
            .expect("providers render"),
        )
        .expect("providers parse");
        let provider = providers
            .blocks()
            .find(|block| {
                block.identifier() == "provider"
                    && block.labels().first().map(|label| label.as_str()) == Some("example_app")
            })
            .expect("the registration provider should be configured");
        assert_eq!(
            provider
                .body()
                .attributes()
                .find(|attribute| attribute.key() == "token")
                .map(|attribute| attribute.expr().to_string()),
            Some("var.token".to_string())
        );

        let outputs = render_body(outputs_body(
            TerraformTarget::Aws,
            1,
            Some(&registration),
            Some(&registration.setup_identity()),
            Vec::new(),
            &[],
            Vec::new(),
        ))
        .expect("outputs");
        assert!(outputs.contains("example_app_deployment.this.deployment_id"));
        assert!(!outputs.contains("deployment_input_values"));
        assert!(!outputs.contains("deployment_token"));
    }

    #[test]
    fn resource_prefix_validation_uses_terraform_supported_regex() {
        let variables = render_body(Body::from(vec![nested(resource_prefix_variable_block())]))
            .expect("variables render");

        assert!(variables.contains("^[a-z][a-z0-9-]{1,38}[a-z0-9]$"));
        assert!(variables.contains("length(regexall(\"--\", var.resource_prefix)) == 0"));
        assert!(!variables.contains("(?="));
    }

    #[test]
    fn product_lifecycle_configures_kubernetes_provider_without_stack_manifests() {
        let module = product_module(false);

        assert!(module
            .get("versions.tf")
            .expect("versions should render")
            .contains("kubernetes = {"));
        assert!(module
            .get("providers.tf")
            .expect("providers should render")
            .contains("provider \"kubernetes\""));
    }

    #[test]
    fn product_lifecycle_reads_only_for_terraform_owned_releases() {
        let helm = product_module(false)
            .get("helm.tf")
            .expect("helm should render")
            .to_string();
        let lifecycle_reads = helm
            .split("resource \"terraform_data\" \"remote_operator_lifecycle_guard\"")
            .next()
            .expect("lifecycle data should precede the guard");
        let helm = compact(&helm);

        assert!(helm.contains(
            "remote_operator_requested_managed = var.helm_install_enabled && var.remote_operator_enabled"
        ));
        assert!(helm.contains(
            "remote_operator_inspect_lifecycle = local.remote_operator_requested_managed || local.remote_operator_pinned_ownership.managed"
        ));
        assert!(helm.contains("count = local.remote_operator_inspect_lifecycle ? 1 : 0"));
        assert!(helm.contains(
            "local.remote_operator_pinned_ownership.managed ? (local.remote_operator_requested_managed && var.kubernetes_namespace == local.remote_operator_pinned_ownership.namespace && var.helm_release_name == local.remote_operator_pinned_ownership.release) : !local.remote_operator_requested_managed"
        ));
        assert!(!lifecycle_reads.contains("depends_on"));
    }

    #[test]
    fn product_credentials_are_created_on_enable_and_reject_stale_revisions() {
        let helm = compact(
            product_module(false)
                .get("helm.tf")
                .expect("helm should render"),
        );

        assert!(helm
            .contains("count = var.helm_install_enabled && var.remote_operator_enabled ? 1 : 0"));
        assert!(helm.contains(
            "\"alien.dev/sync-token-revision\" = tostring(var.remote_operator_sync_token_revision)"
        ));
        assert!(helm.contains(
            "var.remote_operator_sync_token_revision >= local.remote_operator_persisted_sync_token_revision"
        ));
    }

    #[test]
    fn product_collector_token_is_required_only_for_collecting_charts() {
        let optional_collector = product_module(false);
        let required_collector = product_module(true);
        let requirement = "remote_operator_collector_token is required while this product chart's Remote Operator log collector is enabled.";

        assert!(!optional_collector
            .get("helm.tf")
            .expect("helm should render")
            .contains(requirement));
        assert!(required_collector
            .get("helm.tf")
            .expect("helm should render")
            .contains(requirement));
    }

    #[test]
    fn product_lifecycle_prunes_before_enable_and_retains_atomic_rollback_history() {
        let helm = compact(
            product_module(false)
                .get("helm.tf")
                .expect("helm should render"),
        );

        assert!(helm.contains("atomic = true"));
        assert!(helm.contains("max_history = var.remote_operator_enabled ? 2 : 1"));
    }

    #[test]
    fn stack_dependencies_skip_gcp_iam_support_resources() {
        let stack = Stack::new("test".to_string())
            .add_with_dependencies(
                Queue::new("queue".to_string()).build(),
                ResourceLifecycle::Live,
                vec![ResourceRef::new(
                    RemoteStackManagement::RESOURCE_TYPE,
                    "management",
                )],
            )
            .add(
                RemoteStackManagement::new("management".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();

        let mut per_resource = IndexMap::new();
        per_resource.insert(
            "queue".to_string(),
            TfFragment::default()
                .with_resource(resource_block(
                    "google_project_iam_custom_role",
                    "gcp_role_queue_heartbeat_part1",
                    [
                        attr("project", expr::raw("var.gcp_project")),
                        attr("role_id", Expression::String("role_test".to_string())),
                    ],
                ))
                .with_resource(resource_block(
                    "google_pubsub_topic",
                    "queue",
                    [attr("name", Expression::String("queue".to_string()))],
                )),
        );
        per_resource.insert(
            "management".to_string(),
            TfFragment::default().with_resource(resource_block(
                "google_project_iam_member",
                "gcp_role_queue_heartbeat_part1_remote_stack_management_binding_0",
                [
                    attr("project", expr::raw("var.gcp_project")),
                    attr(
                        "role",
                        expr::traversal([
                            "google_project_iam_custom_role",
                            "gcp_role_queue_heartbeat_part1",
                            "name",
                        ]),
                    ),
                ],
            )),
        );

        apply_resource_dependencies(&stack, &mut per_resource);

        let queue_fragment = per_resource.get("queue").expect("queue fragment");
        let custom_role = &queue_fragment.resource_blocks[0];
        let topic = &queue_fragment.resource_blocks[1];

        assert!(!block_has_depends_on(custom_role));
        assert!(block_has_depends_on(topic));
    }
    #[test]
    fn module_input_inventory_includes_resource_files_and_ignores_quoted_examples() {
        let module = ModuleFiles {
            files: IndexMap::from([
                (
                    "variables.tf".to_string(),
                    "variable \"name\" { type = string }".to_string(),
                ),
                (
                    "key.tf".to_string(),
                    "variable \"customer_key\" { default = null }".to_string(),
                ),
                (
                    "locals.tf".to_string(),
                    "locals {\n example = <<EOF\nvariable \"example_only\" {}\nEOF\n}\n"
                        .to_string(),
                ),
                (
                    "README.md".to_string(),
                    "variable \"documentation_only\" {}".to_string(),
                ),
            ]),
        };
        assert_eq!(module.variable_names().unwrap(), ["customer_key", "name"]);
    }

    #[test]
    fn malformed_resource_input_files_cannot_be_advertised_as_a_valid_module() {
        let module = ModuleFiles {
            files: IndexMap::from([("key.tf".to_string(), "variable \"unterminated".to_string())]),
        };
        assert!(module
            .variable_names()
            .unwrap_err()
            .message
            .contains("key.tf"));
    }
}
