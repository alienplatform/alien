//! Top-level Helm chart generator.
//!
//! Drives per-resource [`HelmEmitter`]s through the [`HelmRegistry`] and
//! assembles the chart shell — `Chart.yaml`, the templates, and the
//! values + schema for both bootstrap paths (`registered setup` when
//! `management.deploymentId` is set; external-bindings initialize otherwise).

use crate::emitters::workload_restart;
use crate::{
    emitter::{HelmFragment, InfrastructureValue},
    registry::HelmRegistry,
    signing::SignedChartPins,
};
use alien_core::{
    access_request_crd::AccessRequestCrdNames,
    branded_tag_key,
    import::EmitContext,
    is_deployer_secret_input,
    sync::{OperatorImageReport, OperatorImageSource},
    AzureResourceGroupOutputs, Container, ContainerCode, Daemon, DaemonCode, ErrorData,
    KubernetesCluster, KubernetesClusterOutputs, KubernetesClusterOwnership,
    KubernetesClusterProvider, Platform, RemoteStackManagementOutputs, ResourceLifecycle, Result,
    ServiceAccount, ServiceAccountOutputs, SetupFormat, Stack, StackSettings, Worker, WorkerCode,
    ALIEN_STACK_TAG_KEY,
};
use alien_error::{AlienError, Context, IntoAlienError};
use alien_operations_sdk::KubernetesOperationPermissions;
use alien_permissions::operations::kubernetes::OperatorFeature;
use indexmap::IndexMap;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// Generated Helm chart files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelmChart {
    pub name: String,
    pub files: IndexMap<String, String>,
}

/// Options for Helm chart generation.
pub struct HelmOptions<'a> {
    /// Per-`(ResourceType, Platform)` emitter dispatch. Most callers
    /// pass [`HelmRegistry::built_in()`]; plugin-aware callers extend it
    /// before passing.
    pub registry: &'a HelmRegistry,
    pub stack_settings: StackSettings,
    pub chart_name: String,
}

/// How the Operator authenticates to its manager.
#[derive(Debug, Clone, Copy)]
pub enum ManagementCredential<'a> {
    /// A deployment token, kept in the release Secret.
    Token(&'a str),
    /// A one-use enrollment code. The Operator exchanges it for its own key.
    EnrollmentCode { code: &'a str, audience: &'a str },
}

/// Inputs for rendering `values.yaml` from registered setup state.
pub struct ManagerFetchHelmValuesOptions<'a> {
    pub deployment_id: &'a str,
    pub deployment_name: &'a str,
    pub manager_url: &'a str,
    pub credential: ManagementCredential<'a>,
    /// 64 hex characters, or empty to let the Operator create the key when it first
    /// starts. A key given here is passed to the Operator and never replaces one it has.
    pub runtime_encryption_key: &'a str,
    pub stack: &'a Stack,
    pub stack_state: &'a alien_core::StackState,
    pub stack_settings: &'a StackSettings,
    pub base_platform: Option<Platform>,
    pub region: Option<&'a str>,
    pub gcp_project_id: Option<&'a str>,
    pub azure_location: Option<&'a str>,
}

/// Version of the operator RBAC policy enforced by this generator.
///
/// Renderers expose this value so callers can reject manifests produced by a
/// generator with a different policy. Version 3 replaced the fixed read-only
/// baseline with the Operator runtime rules. Version 4 binds the dynamic
/// container Role only to product charts, retaining access for cleanup when
/// an installed release withdraws image approvals.
pub const OPERATOR_RBAC_POLICY_VERSION: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorPermission {
    /// Diagnose workloads without changing them.
    Diagnostics,
    /// Diagnose workloads and run explicitly approved Kubernetes remediation.
    /// A workload restart is admitted by a cluster policy shipped with the chart
    /// (Kubernetes 1.30 or later): the Operator's patch can change nothing else.
    Remediation,
}

impl OperatorPermission {
    fn as_str(self) -> &'static str {
        match self {
            // Both tiers are observe-only for deployment lifecycle. The tier
            // changes operation RBAC, not ownership of the installed workload.
            Self::Diagnostics | Self::Remediation => "observe",
        }
    }
}

/// How the rendered operator documents are meant to be consumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorOutputFormat {
    /// Flat multi-document manifest for `kubectl apply` to a single cluster.
    /// Namespace and environment name are concrete literals.
    RawManifest,
    /// Helm-templated documents to paste into an existing chart's `templates/`.
    /// Namespace resolves to `.Release.Namespace` and the per-environment name
    /// to `.Release.Name`, so one file serves every install without another value.
    HelmTemplate,
}

/// How much of the cluster the operator manages. This is the single decision
/// that flips a namespaced `Role` to a cluster-wide `ClusterRole` and widens
/// what the operator observes from one namespace to all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorScope {
    /// Manage only the namespace the operator is installed in. Grants a
    /// namespaced `Role`/`RoleBinding`.
    Namespace,
    /// Manage the **whole cluster** (spans namespaces). Grants a
    /// `ClusterRole`/`ClusterRoleBinding`.
    Cluster,
}

impl OperatorScope {
    /// Whether this scope requires cluster-wide (cluster-scoped) RBAC.
    fn is_cluster_wide(self) -> bool {
        matches!(self, OperatorScope::Cluster)
    }
}

pub struct OperatorManifestOptions<'a> {
    pub manager_url: &'a str,
    pub group_token: &'a str,
    pub encryption_key: &'a str,
    pub image: &'a str,
    pub log_collector: Option<OperatorLogCollectorOptions<'a>>,
    /// Optional deployment settings passed to the operator. Default settings
    /// are omitted from the manifest.
    pub stack_settings: Option<&'a StackSettings>,
    /// Names the Kubernetes objects and labels. Stable per app/project — the
    /// same across every customer install. (Formerly `release_name`.)
    pub project_name: &'a str,
    /// The per-environment identity reported as `OPERATOR_NAME`. Required for
    /// `RawManifest`; ignored for `HelmTemplate`, which sources it from
    /// `.Release.Name` so each install is distinct.
    pub environment_name: Option<&'a str>,
    /// The namespace the operator installs into. Required (non-empty) for
    /// `RawManifest`; ignored for `HelmTemplate`, which uses `.Release.Namespace`.
    /// In `Namespace` scope this is also the namespace observed.
    pub install_namespace: Option<&'a str>,
    /// The vendor's brand name (e.g. `acme`, or a real owned domain like
    /// `acme.dev`), used to white-label the access-request CRD
    /// (group/kind/plural). It's slugified, never resolved as DNS — any
    /// stable customer-facing identity works. `None` → the Alien defaults.
    /// Same value the operator carries at runtime, so both agree on the CRD.
    pub label_domain: Option<&'a str>,
    pub scope: OperatorScope,
    /// Optional Kubernetes label selector that narrows what the operator manages,
    /// applied on top of `scope`. Independent of namespace vs cluster scope: a
    /// cluster-scoped operator can still filter to labeled resources, and a
    /// namespaced one can filter within its namespace. `None` manages everything
    /// in scope.
    pub label_selector: Option<&'a str>,
    /// Declared Kubernetes requirements of every enabled operation, builtin
    /// or custom. The generator validates these before applying the
    /// permission ceiling. The Operator's own runtime rules are always added.
    pub custom_operation_permissions: &'a [KubernetesOperationPermissions],
    pub permission: OperatorPermission,
    pub format: OperatorOutputFormat,
}

/// Installer-owned source identity for an exact Operator image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorImageIdentityOptions<'a> {
    /// An immutable image configured directly by the installer.
    Configured,
    /// An immutable image selected from an exact generated package.
    Package {
        /// Exact package ID resolved by the installer.
        package_id: &'a str,
        /// Exact package version resolved by the installer.
        package_version: &'a str,
    },
}

/// Product-chart overrides for an embedded Remote Operator.
///
/// This separate input keeps [`OperatorManifestOptions`] source-compatible for
/// callers that construct it with a struct literal while allowing a product
/// chart to use a setup-owned credentials Secret and release-aware object name.
pub struct ProductOperatorManifestOptions<'a> {
    pub manifest: OperatorManifestOptions<'a>,
    /// Existing Secret containing `sync-token` and `encryption-key`.
    pub credentials_secret_name: &'a str,
    /// Expected lowercase SHA-256 fingerprint of the existing Secret's decoded
    /// `encryption-key`. Product charts normally source this from the reviewed
    /// Helm values that setup produced for the installation.
    pub credentials_encryption_key_sha256: &'a str,
    /// Optional exact Kubernetes object name for standalone manifest
    /// generation. Product chart composition replaces this with a name derived
    /// from the immutable Helm release namespace and name.
    pub resource_name: Option<&'a str>,
}

pub struct OperatorLogCollectorOptions<'a> {
    /// Image used by the node collector when a product chart selects nodeAgent.
    pub image: &'a str,
    /// Credential used by the node collector in standalone manifests.
    pub token: &'a str,
    /// Existing Pod label key to collect. Set together with `pod_label_value`.
    pub pod_label_key: Option<&'a str>,
    /// Existing Pod label value to collect. Set together with `pod_label_key`.
    pub pod_label_value: Option<&'a str>,
}

/// Generate a Helm chart for `stack`. A stack whose settings pin release signing needs
/// [`generate_signed_helm_chart`].
pub fn generate_helm_chart(stack: &Stack, options: HelmOptions<'_>) -> Result<HelmChart> {
    generate_helm_chart_internal(stack, options, None, None)
}

/// Generate the Helm chart of a stack whose settings pin release signing. The chart runs the
/// Operator build `pins` names, which must be the one the signed release lists.
pub fn generate_signed_helm_chart(
    stack: &Stack,
    options: HelmOptions<'_>,
    pins: &SignedChartPins,
) -> Result<HelmChart> {
    generate_helm_chart_internal(stack, options, None, Some(pins))
}

/// Generate a product Helm chart with the Remote Operator in the same release.
pub fn generate_product_helm_chart(
    stack: &Stack,
    options: HelmOptions<'_>,
    remote_operator: ProductOperatorManifestOptions<'_>,
) -> Result<HelmChart> {
    generate_helm_chart_internal(stack, options, Some((remote_operator, None)), None)
}

/// Generate a product Helm chart carrying an exact Remote Operator image receipt.
pub fn generate_product_helm_chart_with_image_identity(
    stack: &Stack,
    options: HelmOptions<'_>,
    remote_operator: ProductOperatorManifestOptions<'_>,
    image_identity: OperatorImageIdentityOptions<'_>,
) -> Result<HelmChart> {
    generate_helm_chart_internal(
        stack,
        options,
        Some((remote_operator, Some(image_identity))),
        None,
    )
}

/// The README section listing each extension the stack uses, with its version and the origins
/// outside the cluster its controllers may call.
fn extensions_md(stack: &Stack) -> Option<String> {
    if stack.extensions.is_empty() {
        return None;
    }
    let lines = stack
        .extensions
        .iter()
        .map(|extension| {
            let mut line = format!("- `{}` version {}.", extension.name, extension.version);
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

fn generate_helm_chart_internal(
    stack: &Stack,
    mut options: HelmOptions<'_>,
    remote_operator: Option<(
        ProductOperatorManifestOptions<'_>,
        Option<OperatorImageIdentityOptions<'_>>,
    )>,
    signing_pins: Option<&SignedChartPins>,
) -> Result<HelmChart> {
    let mut platform_stack = stack.clone();
    alien_core::remove_off_platform_gated_resources(
        &mut platform_stack,
        Platform::Kubernetes,
        options.stack_settings.compute.as_mut(),
    );
    let stack = &platform_stack;
    let chart_name = sanitize_chart_name(&options.chart_name);
    let analysis = ChartAnalysis::from_stack(stack, Some(options.registry))?;

    let stack_json = to_stable_pretty_json(stack).context(ErrorData::JsonSerializationFailed {
        reason: "failed to serialize stack into chart metadata".to_string(),
    })?;
    let stack_settings_json = to_stable_pretty_json(&options.stack_settings).context(
        ErrorData::JsonSerializationFailed {
            reason: "failed to serialize stack settings into chart metadata".to_string(),
        },
    )?;

    let mut files = IndexMap::new();
    files.insert("Chart.yaml".to_string(), chart_yaml(&chart_name, stack));
    files.insert(
        "values.yaml".to_string(),
        values_yaml(&analysis, &options.stack_settings)?,
    );
    files.insert("values.schema.json".to_string(), values_schema_json(stack)?);
    files.insert("templates/_helpers.tpl".to_string(), helpers_tpl());
    let conditional_inputs = stack.inputs().iter().any(|input| input.when.is_some());
    if conditional_inputs {
        files.insert(
            "templates/_inputs.tpl".to_string(),
            stack_inputs_tpl(stack)?,
        );
    }
    files.insert(
        "templates/_runtime-identity.tpl".to_string(),
        include_str!("templates/_runtime-identity.tpl").to_string(),
    );
    files.insert(
        "templates/serviceaccount.yaml".to_string(),
        serviceaccount_tpl(),
    );
    files.insert(
        "templates/role.yaml".to_string(),
        role_tpl(options.stack_settings.signing.is_some()),
    );
    files.insert("templates/rolebinding.yaml".to_string(), rolebinding_tpl());
    files.insert("templates/clusterrole.yaml".to_string(), clusterrole_tpl());
    files.insert(
        "templates/clusterrolebinding.yaml".to_string(),
        clusterrolebinding_tpl(),
    );
    files.insert(
        "templates/secret.yaml".to_string(),
        resolve_template_inputs(secret_tpl(), conditional_inputs),
    );
    files.insert(
        "templates/registry-secret.yaml".to_string(),
        registry_secret_tpl(),
    );
    files.insert(
        "templates/migration-secret.yaml".to_string(),
        include_str!("templates/migration-secret.yaml").to_string(),
    );
    files.insert("templates/configmap.yaml".to_string(), configmap_tpl());
    files.insert(
        "templates/deployment.yaml".to_string(),
        resolve_template_inputs(deployment_tpl(analysis.sandbox_broker), conditional_inputs),
    );
    files.insert(
        "templates/whitelabeled-log-collector-serviceaccount.yaml".to_string(),
        whitelabeled_log_collector_serviceaccount_tpl(),
    );
    files.insert(
        "templates/whitelabeled-log-collector-role.yaml".to_string(),
        whitelabeled_log_collector_role_tpl(),
    );
    files.insert(
        "templates/whitelabeled-log-collector-rolebinding.yaml".to_string(),
        whitelabeled_log_collector_rolebinding_tpl(),
    );
    files.insert(
        "templates/whitelabeled-log-collector-configmap.yaml".to_string(),
        whitelabeled_log_collector_configmap_tpl(),
    );
    files.insert(
        "templates/whitelabeled-log-collector-daemonset.yaml".to_string(),
        whitelabeled_log_collector_daemonset_tpl(),
    );
    files.insert("templates/pvc.yaml".to_string(), pvc_tpl());
    files.insert(
        "templates/service.yaml".to_string(),
        service_tpl(analysis.sandbox_broker),
    );
    files.insert(
        "templates/runtime-cleanup-scope.yaml".to_string(),
        runtime_cleanup_scope_tpl(),
    );
    files.insert(
        "templates/runtime-cleanup-history-prune.yaml".to_string(),
        runtime_cleanup_history_prune_tpl(),
    );
    files.insert("templates/cleanup-job.yaml".to_string(), cleanup_job_tpl());
    files.insert(
        "templates/cluster-bootstrap.yaml".to_string(),
        cluster_bootstrap_tpl(),
    );
    files.insert(
        "templates/poddisruptionbudget.yaml".to_string(),
        poddisruptionbudget_tpl(),
    );
    files.insert(
        "templates/priorityclass.yaml".to_string(),
        priorityclass_tpl(),
    );
    files.insert(
        "templates/networkpolicy.yaml".to_string(),
        networkpolicy_tpl(),
    );
    let has_remote_operator = remote_operator.is_some();

    if let Some((remote_operator, image_identity)) = remote_operator {
        crate::signing::refuse_remote_operator(&options.stack_settings)?;
        add_remote_operator_files(&mut files, remote_operator, image_identity)?;
    }

    if let Some(notes) = deployer_secret_notes_tpl(stack) {
        files
            .entry("templates/NOTES.txt".to_string())
            .and_modify(|existing| {
                existing.push('\n');
                existing.push_str(&notes);
            })
            .or_insert(notes);
    }

    files
        .entry("templates/NOTES.txt".to_string())
        .and_modify(|existing| {
            existing.push('\n');
            existing.push_str(&management_url_notes_tpl());
        })
        .or_insert_with(management_url_notes_tpl);

    files.insert(
        "templates/_infrastructure.tpl".into(),
        infrastructure_helpers_tpl(),
    );
    files.insert(
        "templates/postgres.yaml".into(),
        crate::postgres::TEMPLATE.into(),
    );

    // Per-resource extra templates contributed by emitters.
    for (path, contents) in &analysis.extra_templates {
        files.insert(format!("templates/{path}"), contents.clone());
    }

    files.insert(
        "examples/eks.yaml".to_string(),
        eks_values_example(&analysis),
    );
    files.insert(
        "examples/gke.yaml".to_string(),
        gke_values_example(&analysis),
    );
    files.insert(
        "examples/aks.yaml".to_string(),
        aks_values_example(&analysis),
    );
    files.insert(
        "examples/onprem.yaml".to_string(),
        onprem_values_example(&analysis),
    );
    files.insert(
        "examples/bootstrap.yaml".to_string(),
        bootstrap_values_example(),
    );
    files.insert(
        "examples/gitops/flux.yaml".to_string(),
        flux_example(&chart_name),
    );
    files.insert(
        "examples/gitops/argocd.yaml".to_string(),
        argocd_example(&chart_name),
    );
    let mut readme = readme_md(&chart_name);
    if analysis
        .postgres
        .as_object()
        .is_some_and(|databases| !databases.is_empty())
    {
        readme.push_str(crate::postgres::README);
    }

    if has_remote_operator {
        readme.push_str(
            "\n## Runtime cleanup and Helm history\n\nRuntime cleanup and Pod log collection default to the deployment resource prefix (`serviceAccountPrefix`). Helm upgrades automatically preserve the existing immutable cleanup scope. Pod log collection follows the resource prefix independently. For GitOps or offline rendering, set `logCollector.scope.deploymentLabelValue` to the installed cleanup ConfigMap’s `data.labelValue` before upgrading, and render upgrades with `helm template --is-upgrade`; without cluster lookup an upgrade with no explicit scope is refused. Renderers that do not identify upgrades must preserve this value explicitly. Use `logCollector.scope.podLabelKey` and `podLabelValue` to override workload log selection. An older mismatched cleanup scope does not remove those workloads; they require separately scoped cleanup.\n\nRuntime cleanup uses the Secret Helm history backend by default. When Helm is configured with `HELM_DRIVER=configmap`, set `runtime.cleanup.onUninstall.helmHistoryBackend=configmap`. The SQL and memory backends are unsupported because the chart cannot verify and prune unsafe rollback history.\n\n## Remote Operator\n\nThe Remote Operator is disabled by default and adds no cluster-scoped resources until enabled. Install or upgrade the chart once with it disabled, then enable it in a second upgrade with `remoteOperator.bootstrapIdentity=true`; this proves that Helm uses a supported Kubernetes history backend before any durable identity is created. Enabling it may create the shared access-request CustomResourceDefinition and therefore requires cluster-administrator approval. The chart retains that CRD on rollback and uninstall, reuses an existing matching definition without adopting it, and refuses a conflicting definition instead of changing it. Protected upgrades use the Secret Helm history backend by default. When Helm is configured with `HELM_DRIVER=configmap`, set both `runtime.cleanup.onUninstall.helmHistoryBackend=configmap` and `remoteOperator.helmHistoryBackend=configmap`. Before identity creation, a credential-free one-shot Job mounts the exact pending Helm record from that backend and verifies a render-specific proof, so stale records cannot authorize an upgrade. The SQL and memory storage backends are rejected because the chart cannot verify or prune their rollback history. Uninstall permanently retires this release by deleting its exact retained identity records and identity PVC.\n",
        );
    }
    if let Some(section) = extensions_md(stack) {
        readme.push_str(&section);
    }
    files.insert("README.md".to_string(), readme);
    files.insert(
        "files/stack.json".to_string(),
        ensure_trailing_newline(stack_json),
    );
    files.insert(
        "files/stack-settings.json".to_string(),
        ensure_trailing_newline(stack_settings_json),
    );
    crate::signing::add_signing(&mut files, &options.stack_settings, signing_pins)?;

    Ok(HelmChart {
        name: chart_name,
        files,
    })
}

fn add_remote_operator_files(
    files: &mut IndexMap<String, String>,
    mut options: ProductOperatorManifestOptions<'_>,
    image_identity: Option<OperatorImageIdentityOptions<'_>>,
) -> Result<()> {
    if options.manifest.format != OperatorOutputFormat::HelmTemplate {
        return Err(AlienError::new(ErrorData::GenericError {
            message: "a product chart requires the Helm Remote Operator template".to_string(),
        }));
    }

    let chart = files.get_mut("Chart.yaml").ok_or_else(|| {
        AlienError::new(ErrorData::GenericError {
            message: "the product chart is missing Chart.yaml".to_string(),
        })
    })?;
    chart.push_str("annotations:\n  alien.dev/remote-operator-lifecycle: \"v2\"\n");

    if let Some(collector) = options.manifest.log_collector.as_ref() {
        if let (Some(key), Some(value)) = (collector.pod_label_key, collector.pod_label_value) {
            let values = files.get_mut("values.yaml").ok_or_else(|| {
                AlienError::new(ErrorData::GenericError {
                    message: "the product chart is missing values.yaml".to_string(),
                })
            })?;
            let default_key = "    podLabelKey: \"\"";
            let default_value = "    podLabelValue: \"\"";
            if !values.contains(default_key) || !values.contains(default_value) {
                return Err(AlienError::new(ErrorData::GenericError {
                    message: "the product chart is missing its Pod log selector defaults"
                        .to_string(),
                }));
            }
            *values = values
                .replacen(
                    default_key,
                    &format!("    podLabelKey: {}", yaml_string(key)),
                    1,
                )
                .replacen(
                    default_value,
                    &format!("    podLabelValue: {}", yaml_string(value)),
                    1,
                );
        }
    }

    if let Some(label_domain) = options.manifest.label_domain {
        let values = files.get_mut("values.yaml").ok_or_else(|| {
            AlienError::new(ErrorData::GenericError {
                message: "the product chart is missing values.yaml".to_string(),
            })
        })?;
        let default_label_key = "    deploymentLabelKey: \"alien.dev/deployment\"";
        let default_legacy_label_key = "    legacyDeploymentLabelKey: \"\"";
        if !values.contains(default_label_key) {
            return Err(AlienError::new(ErrorData::GenericError {
                message: "the product chart is missing its runtime deployment label key"
                    .to_string(),
            }));
        }
        if !values.contains(default_legacy_label_key) {
            return Err(AlienError::new(ErrorData::GenericError {
                message: "the product chart is missing its legacy runtime deployment label key"
                    .to_string(),
            }));
        }
        let deployment_label_key = branded_tag_key(
            alien_core::access_request_crd::current_kubernetes_label_domain(label_domain),
            ALIEN_STACK_TAG_KEY,
        );
        *values = values.replacen(
            default_label_key,
            &format!(
                "    deploymentLabelKey: {}",
                yaml_string(&deployment_label_key)
            ),
            1,
        );
        if let Some(legacy_label_domain) =
            alien_core::access_request_crd::explicit_legacy_kubernetes_label_domain(label_domain)
        {
            let legacy_deployment_label_key =
                branded_tag_key(legacy_label_domain, ALIEN_STACK_TAG_KEY);
            *values = values.replacen(
                default_legacy_label_key,
                &format!(
                    "    legacyDeploymentLabelKey: {}",
                    yaml_string(&legacy_deployment_label_key)
                ),
                1,
            );
        }
    }

    let identity_record = remote_operator_identity_record_tpl(
        options.credentials_secret_name,
        options.credentials_encryption_key_sha256,
    );
    options.resource_name = Some("{{ include \"deployment.remoteOperatorResourceName\" . }}");
    let manifest = generate_product_operator_manifest_with_identity_marker(
        options,
        Some("{{ include \"deployment.remoteOperatorIdentityInitializedName\" . }}"),
        Some("{{ include \"deployment.remoteOperatorLogCollectorName\" . }}"),
        image_identity,
        true,
    )?;
    let mut crd = None;
    let mut templates = Vec::new();
    for document in manifest
        .split("\n---\n")
        .map(str::trim)
        .filter(|doc| !doc.is_empty())
    {
        let kind = document
            .lines()
            .find_map(|line| line.strip_prefix("kind: "))
            .map(|kind| kind.trim_matches(['\'', '"']));
        if kind == Some("CustomResourceDefinition") {
            if crd.replace(document).is_some() {
                return Err(AlienError::new(ErrorData::GenericError {
                    message: "the Remote Operator renderer emitted more than one CRD".to_string(),
                }));
            }
        } else {
            templates.push(document);
        }
    }
    let crd = crd.ok_or_else(|| {
        AlienError::new(ErrorData::GenericError {
            message: "the Remote Operator renderer did not emit its access-request CRD".to_string(),
        })
    })?;
    if templates.is_empty() {
        return Err(AlienError::new(ErrorData::GenericError {
            message: "the Remote Operator renderer did not emit workload resources".to_string(),
        }));
    }

    files.insert(
        "templates/remote-operator-crd.yaml".to_string(),
        remote_operator_crd_tpl(crd)?,
    );
    files.insert(
        "templates/remote-operator.yaml".to_string(),
        format!(
            "{{{{- define \"deployment.remoteOperatorResources\" }}}}\n{}\n{{{{- end }}}}\n{{{{- if .Values.remoteOperator.enabled }}}}\n{{{{ include \"deployment.remoteOperatorResources\" . }}}}\n{{{{- end }}}}\n",
            templates.join("\n---\n")
        ),
    );
    files.insert(
        "templates/remote-operator-identity-record.yaml".to_string(),
        identity_record,
    );
    files.insert(
        "templates/remote-operator-lifecycle-capability.yaml".to_string(),
        remote_operator_lifecycle_capability_tpl(),
    );
    files.insert(
        "templates/remote-operator-cleanup-rbac.yaml".to_string(),
        remote_operator_cleanup_rbac_tpl(),
    );
    files.insert(
        "templates/remote-operator-identity-initialized.yaml".to_string(),
        remote_operator_identity_initialized_tpl(),
    );
    files.insert(
        "templates/remote-operator-identity-initialized-rbac.yaml".to_string(),
        remote_operator_identity_initialized_rbac_tpl(),
    );
    files.insert(
        "templates/remote-operator-history-backend-check.yaml".to_string(),
        remote_operator_history_backend_check_tpl(),
    );
    files.insert(
        "templates/remote-operator-identity-gate.yaml".to_string(),
        remote_operator_identity_gate_tpl(),
    );
    files.insert(
        "templates/remote-operator-identity-complete.yaml".to_string(),
        remote_operator_identity_completion_tpl(),
    );
    files.insert(
        "templates/remote-operator-checks.yaml".to_string(),
        remote_operator_checks_tpl(),
    );
    files.insert(
        "templates/remote-operator-cleanup-job.yaml".to_string(),
        remote_operator_cleanup_job_tpl(),
    );
    files.insert(
        "templates/remote-operator-rollback-guard.yaml".to_string(),
        remote_operator_rollback_guard_tpl(),
    );
    files.insert(
        "templates/NOTES.txt".to_string(),
        remote_operator_removal_notes_tpl(),
    );

    let values = files.get_mut("values.yaml").ok_or_else(|| {
        AlienError::new(ErrorData::GenericError {
            message: "the product chart is missing values.yaml".to_string(),
        })
    })?;
    values.push_str(remote_operator_values());

    let schema = files.get_mut("values.schema.json").ok_or_else(|| {
        AlienError::new(ErrorData::GenericError {
            message: "the product chart is missing values.schema.json".to_string(),
        })
    })?;
    let mut schema_json: serde_json::Value = serde_json::from_str(schema)
        .into_alien_error()
        .context(ErrorData::JsonSerializationFailed {
            reason: "failed to parse the product chart values schema".to_string(),
        })?;
    let properties = schema_json
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(|| {
            AlienError::new(ErrorData::GenericError {
                message: "the product chart values schema has no properties object".to_string(),
            })
        })?;
    properties.insert(
        "remoteOperator".to_string(),
        remote_operator_values_schema(),
    );
    *schema = serde_json::to_string_pretty(&schema_json)
        .into_alien_error()
        .context(ErrorData::JsonSerializationFailed {
            reason: "failed to serialize the product chart values schema".to_string(),
        })?;
    schema.push('\n');

    Ok(())
}

fn remote_operator_crd_tpl(crd: &str) -> Result<String> {
    let parsed: serde_yaml::Value = serde_yaml::from_str(crd).into_alien_error().context(
        ErrorData::JsonSerializationFailed {
            reason: "failed to parse the Remote Operator access-request CRD".to_string(),
        },
    )?;
    let crd_name = parsed
        .get("metadata")
        .and_then(|metadata| metadata.get("name"))
        .and_then(serde_yaml::Value::as_str)
        .ok_or_else(|| {
            AlienError::new(ErrorData::GenericError {
                message: "the Remote Operator access-request CRD has no metadata.name".to_string(),
            })
        })?;
    let retained_crd = crd.replacen(
        "metadata:\n",
        "metadata:\n  annotations:\n    helm.sh/resource-policy: keep\n",
        1,
    );
    if retained_crd == crd {
        return Err(AlienError::new(ErrorData::GenericError {
            message: "the Remote Operator access-request CRD has no metadata block".to_string(),
        }));
    }

    Ok(format!(
        r#"{{{{- define "deployment.remoteOperatorAccessRequestCrd" -}}}}
{retained_crd}{{{{- end -}}}}
{{{{- if .Values.remoteOperator.enabled -}}}}
{{{{- $existing := lookup "apiextensions.k8s.io/v1" "CustomResourceDefinition" "" "{crd_name}" -}}}}
{{{{- if not $existing }}}}
{{{{ include "deployment.remoteOperatorAccessRequestCrd" . }}}}
{{{{- end }}}}
{{{{- end }}}}
"#
    ))
}

fn remote_operator_identity_record_tpl(
    credentials_secret_name: &str,
    credentials_encryption_key_sha256: &str,
) -> String {
    format!(
        r#"{{{{- define "deployment.remoteOperatorReleaseIdentity" -}}}}
{{{{- printf "%s/%s" .Release.Namespace .Release.Name | sha256sum | trunc 16 -}}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorResourceName" -}}}}
{{{{- $releasePrefix := regexReplaceAll "[^a-z0-9-]+" (lower .Release.Name) "-" | trunc 21 | trimAll "-" -}}}}
{{{{- $releaseIdentity := include "deployment.remoteOperatorReleaseIdentity" . -}}}}
{{{{- printf "%s-remote-operator-%s" $releasePrefix $releaseIdentity | trunc 63 | trimSuffix "-" -}}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorIdentityRecordName" -}}}}
{{{{ include "deployment.remoteOperatorResourceName" . }}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorCredentialsSecretName" -}}}}
{credentials_secret_name}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorEncryptionKeySha256" -}}}}
{credentials_encryption_key_sha256}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorIdentityCompletionName" -}}}}
{{{{ printf "%s-complete" (include "deployment.remoteOperatorIdentityRecordName" .) | trunc 253 | trimSuffix "-" }}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorIdentityInitializedName" -}}}}
{{{{ printf "%s-initialized" (include "deployment.remoteOperatorIdentityRecordName" .) | trunc 253 | trimSuffix "-" }}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorIdentityInitializedRbacName" -}}}}
{{{{- $releasePrefix := regexReplaceAll "[^a-z0-9-]+" (lower .Release.Name) "-" | trunc 30 | trimAll "-" -}}}}
{{{{- $releaseIdentity := include "deployment.remoteOperatorReleaseIdentity" . -}}}}
{{{{- printf "%s-identity-init-%s" $releasePrefix $releaseIdentity | trunc 63 | trimSuffix "-" -}}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorHistoryBackendCheckName" -}}}}
{{{{- $releasePrefix := regexReplaceAll "[^a-z0-9-]+" (lower .Release.Name) "-" | trunc 30 | trimAll "-" -}}}}
{{{{- $releaseIdentity := include "deployment.remoteOperatorReleaseIdentity" . -}}}}
{{{{- printf "%s-history-check-%s" $releasePrefix $releaseIdentity | trunc 63 | trimSuffix "-" -}}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorLogCollectorName" -}}}}
{{{{- $releasePrefix := regexReplaceAll "[^a-z0-9-]+" (lower .Release.Name) "-" | trunc 22 | trimAll "-" -}}}}
{{{{- $releaseIdentity := include "deployment.remoteOperatorReleaseIdentity" . -}}}}
{{{{- printf "%s-log-collector-%s" $releasePrefix $releaseIdentity }}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorLogCollectorDaemonSetName" -}}}}
{{{{- $releasePrefix := regexReplaceAll "[^a-z0-9-]+" (lower .Release.Name) "-" | trunc 19 | trimAll "-" -}}}}
{{{{- $releaseIdentity := include "deployment.remoteOperatorReleaseIdentity" . -}}}}
{{{{- printf "%s-log-collector-v2-%s" $releasePrefix $releaseIdentity }}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorLifecycleCapabilityName" -}}}}
{{{{ printf "%s-lifecycle-v2" (include "deployment.remoteOperatorIdentityRecordName" .) | trunc 253 | trimSuffix "-" }}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorCleanupName" -}}}}
{{{{- $releasePrefix := regexReplaceAll "[^a-z0-9-]+" (lower .Release.Name) "-" | trunc 30 | trimAll "-" -}}}}
{{{{- $releaseIdentity := include "deployment.remoteOperatorReleaseIdentity" . -}}}}
{{{{ printf "%s-cleanup-%s" $releasePrefix $releaseIdentity }}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorIdentityGateName" -}}}}
{{{{- $releasePrefix := regexReplaceAll "[^a-z0-9-]+" (lower .Release.Name) "-" | trunc 30 | trimAll "-" -}}}}
{{{{- $releaseIdentity := include "deployment.remoteOperatorReleaseIdentity" . -}}}}
{{{{ printf "%s-identity-gate-%s" $releasePrefix $releaseIdentity }}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorRemovalConfirmed" -}}}}
{{{{- if and (not .Values.remoteOperator.enabled) (eq (default "" .Values.remoteOperator.confirmRemoval | toString) .Release.Name) -}}}}
true
{{{{- end -}}}}
{{{{- end -}}}}
{{{{- define "deployment.remoteOperatorRollbackGuardName" -}}}}
{{{{- $releasePrefix := regexReplaceAll "[^a-z0-9-]+" (lower .Release.Name) "-" | trunc 30 | trimAll "-" -}}}}
{{{{- $releaseIdentity := include "deployment.remoteOperatorReleaseIdentity" . -}}}}
{{{{ printf "%s-rollback-guard-%s" $releasePrefix $releaseIdentity | trunc 63 | trimSuffix "-" }}}}
{{{{- end -}}}}
{{{{- if .Values.remoteOperator.enabled -}}}}
{{{{- $identityRecordName := include "deployment.remoteOperatorIdentityRecordName" . -}}}}
{{{{- $identityRecord := lookup "v1" "ConfigMap" .Release.Namespace $identityRecordName -}}}}
{{{{- if not $identityRecord }}}}
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{{{ $identityRecordName }}}}
  namespace: {{{{ .Release.Namespace }}}}
  annotations:
    meta.helm.sh/release-name: {{{{ .Release.Name | quote }}}}
    meta.helm.sh/release-namespace: {{{{ .Release.Namespace | quote }}}}
    helm.sh/hook: pre-install,pre-upgrade
    helm.sh/hook-weight: "-100"
    helm.sh/resource-policy: keep
  labels:
    app.kubernetes.io/managed-by: {{{{ .Release.Service | quote }}}}
    app.kubernetes.io/instance: {{{{ .Release.Name | quote }}}}
    alien.dev/remote-operator-identity-record: "true"
    alien.dev/remote-operator-identity-phase: prepared
    alien.dev/remote-operator-release-id: {{{{ include "deployment.remoteOperatorReleaseIdentity" . | quote }}}}
immutable: true
data:
  version: "3"
  credentialsSecretName: {{{{ include "deployment.remoteOperatorCredentialsSecretName" . | trim | quote }}}}
  encryptionKeySha256: {{{{ include "deployment.remoteOperatorEncryptionKeySha256" . | trim | quote }}}}
{{{{- end }}}}
{{{{- end }}}}
"#,
        credentials_secret_name = credentials_secret_name,
        credentials_encryption_key_sha256 = credentials_encryption_key_sha256,
    )
}

fn remote_operator_lifecycle_capability_tpl() -> String {
    r#"{{- $lifecycleCapabilityName := include "deployment.remoteOperatorLifecycleCapabilityName" . -}}
{{- $lifecycleCapability := lookup "v1" "ConfigMap" .Release.Namespace $lifecycleCapabilityName -}}
{{- $firstGuardRevision := .Release.Revision -}}
{{- if $lifecycleCapability -}}
  {{- $firstGuardRevision = index (default dict $lifecycleCapability.data) "firstGuardRevision" -}}
{{- end }}
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ $lifecycleCapabilityName }}
  namespace: {{ .Release.Namespace }}
  annotations:
    meta.helm.sh/release-name: {{ .Release.Name | quote }}
    meta.helm.sh/release-namespace: {{ .Release.Namespace | quote }}
  labels:
    app.kubernetes.io/managed-by: {{ .Release.Service | quote }}
    app.kubernetes.io/instance: {{ .Release.Name | quote }}
    alien.dev/remote-operator-lifecycle-capability: "v2"
    alien.dev/remote-operator-release-id: {{ include "deployment.remoteOperatorReleaseIdentity" . | quote }}
immutable: true
data:
  version: "2"
  firstGuardRevision: {{ $firstGuardRevision | quote }}
"#
    .to_string()
}

fn remote_operator_cleanup_rbac_tpl() -> String {
    r#"{{- $cleanupName := include "deployment.remoteOperatorCleanupName" . -}}
{{- $identityRecordName := include "deployment.remoteOperatorIdentityRecordName" . -}}
{{- $identityInitializedName := include "deployment.remoteOperatorIdentityInitializedName" . -}}
{{- $identityCompletionName := include "deployment.remoteOperatorIdentityCompletionName" . -}}
{{- $lifecycleCapabilityName := include "deployment.remoteOperatorLifecycleCapabilityName" . -}}
apiVersion: v1
kind: ServiceAccount
metadata:
  name: {{ $cleanupName }}
  namespace: {{ .Release.Namespace }}
  annotations:
    meta.helm.sh/release-name: {{ .Release.Name | quote }}
    meta.helm.sh/release-namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: {{ $cleanupName }}
  namespace: {{ .Release.Namespace }}
  annotations:
    meta.helm.sh/release-name: {{ .Release.Name | quote }}
    meta.helm.sh/release-namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
rules:
  - apiGroups: [""]
    resources: ["configmaps"]
    resourceNames:
      - {{ $identityRecordName }}
      - {{ $identityInitializedName }}
      - {{ $identityCompletionName }}
      - {{ $lifecycleCapabilityName }}
    verbs: ["get", "delete"]
  - apiGroups: [""]
    resources: ["persistentvolumeclaims"]
    resourceNames:
      - {{ printf "%s-identity" $identityRecordName }}
    verbs: ["get", "delete"]
  - apiGroups: ["apps"]
    resources: ["deployments"]
    resourceNames:
      - {{ $identityRecordName }}
    verbs: ["get", "delete"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: {{ $cleanupName }}
  namespace: {{ .Release.Namespace }}
  annotations:
    meta.helm.sh/release-name: {{ .Release.Name | quote }}
    meta.helm.sh/release-namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
subjects:
  - kind: ServiceAccount
    name: {{ $cleanupName }}
    namespace: {{ .Release.Namespace }}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: {{ $cleanupName }}
"#
    .to_string()
}

fn remote_operator_identity_initialized_tpl() -> String {
    r#"{{- if .Values.remoteOperator.enabled -}}
{{- $identityInitializedName := include "deployment.remoteOperatorIdentityInitializedName" . -}}
{{- $identityInitialized := lookup "v1" "ConfigMap" .Release.Namespace $identityInitializedName -}}
{{- if not $identityInitialized }}
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ $identityInitializedName }}
  namespace: {{ .Release.Namespace }}
  annotations:
    meta.helm.sh/release-name: {{ .Release.Name | quote }}
    meta.helm.sh/release-namespace: {{ .Release.Namespace | quote }}
    helm.sh/resource-policy: keep
  labels:
    app.kubernetes.io/managed-by: {{ .Release.Service | quote }}
    app.kubernetes.io/instance: {{ .Release.Name | quote }}
    alien.dev/remote-operator-identity-phase: pending
    alien.dev/remote-operator-release-id: {{ include "deployment.remoteOperatorReleaseIdentity" . | quote }}
immutable: false
data:
  version: "1"
  identityRecordName: {{ include "deployment.remoteOperatorIdentityRecordName" . | quote }}
{{- end }}
{{- end }}
"#
    .to_string()
}

fn remote_operator_identity_initialized_rbac_tpl() -> String {
    r#"{{- if .Values.remoteOperator.enabled }}
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: {{ include "deployment.remoteOperatorIdentityInitializedRbacName" . }}
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
rules:
  - apiGroups: [""]
    resources: ["configmaps"]
    resourceNames:
      - {{ include "deployment.remoteOperatorIdentityInitializedName" . }}
    verbs: ["get", "patch", "update"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: {{ include "deployment.remoteOperatorIdentityInitializedRbacName" . }}
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
subjects:
  - kind: ServiceAccount
    name: {{ include "deployment.remoteOperatorResourceName" . }}
    namespace: {{ .Release.Namespace }}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: {{ include "deployment.remoteOperatorIdentityInitializedRbacName" . }}
{{- end }}
"#
    .to_string()
}

fn remote_operator_identity_completion_tpl() -> String {
    r#"{{- if .Values.remoteOperator.enabled -}}
{{- $identityCompletionName := include "deployment.remoteOperatorIdentityCompletionName" . -}}
{{- $identityCompletion := lookup "v1" "ConfigMap" .Release.Namespace $identityCompletionName -}}
{{- if not $identityCompletion }}
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ $identityCompletionName }}
  namespace: {{ .Release.Namespace }}
  annotations:
    meta.helm.sh/release-name: {{ .Release.Name | quote }}
    meta.helm.sh/release-namespace: {{ .Release.Namespace | quote }}
    helm.sh/hook: post-install,post-upgrade
    helm.sh/hook-weight: "100"
    helm.sh/resource-policy: keep
  labels:
    app.kubernetes.io/managed-by: {{ .Release.Service | quote }}
    app.kubernetes.io/instance: {{ .Release.Name | quote }}
    alien.dev/remote-operator-identity-phase: complete
    alien.dev/remote-operator-release-id: {{ include "deployment.remoteOperatorReleaseIdentity" . | quote }}
immutable: true
data:
  version: "1"
  identityRecordName: {{ include "deployment.remoteOperatorIdentityRecordName" . | quote }}
{{- end }}
{{- end }}
"#
    .to_string()
}

fn remote_operator_history_backend_check_tpl() -> String {
    r#"{{- if and .Release.IsUpgrade .Values.remoteOperator.enabled }}
{{- $checkName := include "deployment.remoteOperatorHistoryBackendCheckName" . -}}
{{- $historyRecordName := printf "sh.helm.release.v1.%s.v%d" .Release.Name (.Release.Revision | int) -}}
apiVersion: batch/v1
kind: Job
metadata:
  name: {{ $checkName }}
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
  annotations:
    "helm.sh/hook": pre-upgrade
    "helm.sh/hook-weight": "-127"
    "helm.sh/hook-delete-policy": before-hook-creation,hook-succeeded,hook-failed
spec:
  backoffLimit: 0
  template:
    metadata:
      labels:
        {{- include "deployment.hookLabels" . | nindent 8 }}
    spec:
      automountServiceAccountToken: false
      restartPolicy: Never
      {{- with $.Values.runtime.imagePullSecrets }}
      imagePullSecrets:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
        seccompProfile:
          type: RuntimeDefault
      volumes:
        - name: helm-history
          {{- if eq .Values.remoteOperator.helmHistoryBackend "secret" }}
          secret:
            secretName: {{ $historyRecordName | quote }}
          {{- else }}
          configMap:
            name: {{ $historyRecordName | quote }}
          {{- end }}
      containers:
        - name: verify-history-backend
          image: {{ include "deployment.image" (dict "root" $ "repository" (dig "image" "repository" "alpine/k8s" (dig "cleanup" "onUninstall" dict .Values.runtime)) "tag" (dig "image" "tag" "1.32.0" (dig "cleanup" "onUninstall" dict .Values.runtime)) "digest" (dig "image" "digest" "" (dig "cleanup" "onUninstall" dict .Values.runtime))) | quote }}
          imagePullPolicy: {{ dig "image" "pullPolicy" "IfNotPresent" (dig "cleanup" "onUninstall" dict .Values.runtime) }}
          securityContext:
            allowPrivilegeEscalation: false
            capabilities:
              drop: [ALL]
          command:
            - /bin/sh
            - -ec
            - |
              history_proof={{ randAlphaNum 32 | quote }}
              if ! base64 -d /history/release | gzip -d | grep -F -q "$history_proof"; then
                echo "The configured Helm history backend does not contain this exact pending upgrade. Refusing to initialize Remote Operator identity." >&2
                exit 1
              fi
          volumeMounts:
            - name: helm-history
              mountPath: /history
              readOnly: true
{{- end }}
"#
    .to_string()
}

fn remote_operator_identity_gate_tpl() -> String {
    r#"{{- if .Values.remoteOperator.enabled }}
apiVersion: batch/v1
kind: Job
metadata:
  name: {{ include "deployment.remoteOperatorIdentityGateName" . }}
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
  annotations:
    "helm.sh/hook": post-install,post-upgrade
    "helm.sh/hook-weight": "90"
    "helm.sh/hook-delete-policy": before-hook-creation,hook-succeeded
spec:
  backoffLimit: 0
  template:
    metadata:
      labels:
        {{- include "deployment.hookLabels" . | nindent 8 }}
    spec:
      serviceAccountName: {{ include "deployment.managerServiceAccountName" . }}
      restartPolicy: Never
      {{- with $.Values.runtime.imagePullSecrets }}
      imagePullSecrets:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
        seccompProfile:
          type: RuntimeDefault
      containers:
        - name: wait-for-identity
          image: {{ include "deployment.image" (dict "root" $ "repository" (dig "image" "repository" "alpine/k8s" (dig "cleanup" "onUninstall" dict .Values.runtime)) "tag" (dig "image" "tag" "1.32.0" (dig "cleanup" "onUninstall" dict .Values.runtime)) "digest" (dig "image" "digest" "" (dig "cleanup" "onUninstall" dict .Values.runtime))) | quote }}
          imagePullPolicy: {{ dig "image" "pullPolicy" "IfNotPresent" (dig "cleanup" "onUninstall" dict .Values.runtime) }}
          securityContext:
            allowPrivilegeEscalation: false
            capabilities:
              drop: [ALL]
          command:
            - /bin/sh
            - -ec
            - |
              deployment_name={{ include "deployment.remoteOperatorResourceName" . | quote }}
              deployment_ready=false
              for _ in $(seq 1 150); do
                generation="$(kubectl --namespace={{ .Release.Namespace | quote }} get deployment "$deployment_name" --output='jsonpath={.metadata.generation}')"
                observed="$(kubectl --namespace={{ .Release.Namespace | quote }} get deployment "$deployment_name" --output='jsonpath={.status.observedGeneration}')"
                desired="$(kubectl --namespace={{ .Release.Namespace | quote }} get deployment "$deployment_name" --output='jsonpath={.spec.replicas}')"
                available="$(kubectl --namespace={{ .Release.Namespace | quote }} get deployment "$deployment_name" --output='jsonpath={.status.availableReplicas}')"
                desired="${desired:-1}"
                available="${available:-0}"
                if [ "$observed" = "$generation" ] && [ "$available" = "$desired" ]; then
                  deployment_ready=true
                  break
                fi
                sleep 2
              done
              if [ "$deployment_ready" != "true" ]; then
                echo "Remote Operator deployment $deployment_name did not become ready within 5 minutes." >&2
                exit 1
              fi
              initialized_name={{ include "deployment.remoteOperatorIdentityInitializedName" . | quote }}
              phase="$(kubectl --namespace={{ .Release.Namespace | quote }} get configmap "$initialized_name" --output='jsonpath={.metadata.labels.alien\.dev/remote-operator-identity-phase}')"
              immutable="$(kubectl --namespace={{ .Release.Namespace | quote }} get configmap "$initialized_name" --output='jsonpath={.immutable}')"
              if [ "$phase" != "initialized" ] || [ "$immutable" != "true" ]; then
                echo "Remote Operator became ready without recording a durable initialized identity." >&2
                exit 1
              fi
{{- end }}
"#
    .to_string()
}

fn remote_operator_cleanup_job_tpl() -> String {
    r#"{{- $identityRecordName := include "deployment.remoteOperatorIdentityRecordName" . -}}
{{- $identityInitializedName := include "deployment.remoteOperatorIdentityInitializedName" . -}}
{{- $identityCompletionName := include "deployment.remoteOperatorIdentityCompletionName" . -}}
{{- $lifecycleCapabilityName := include "deployment.remoteOperatorLifecycleCapabilityName" . -}}
{{- $identityRecord := lookup "v1" "ConfigMap" .Release.Namespace $identityRecordName -}}
{{- $identityInitialized := lookup "v1" "ConfigMap" .Release.Namespace $identityInitializedName -}}
{{- $identityCompletion := lookup "v1" "ConfigMap" .Release.Namespace $identityCompletionName -}}
{{- $lifecycleCapability := lookup "v1" "ConfigMap" .Release.Namespace $lifecycleCapabilityName -}}
{{- if or (not .Values.remoteOperator.enabled) $lifecycleCapability }}
apiVersion: batch/v1
kind: Job
metadata:
  name: {{ include "deployment.remoteOperatorCleanupName" . }}
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
  annotations:
    "helm.sh/hook": pre-delete
    "helm.sh/hook-weight": "-20"
    "helm.sh/hook-delete-policy": before-hook-creation,hook-succeeded,hook-failed
spec:
  backoffLimit: 1
  template:
    metadata:
      labels:
        {{- include "deployment.hookLabels" . | nindent 8 }}
    spec:
      serviceAccountName: {{ include "deployment.remoteOperatorCleanupName" . }}
      restartPolicy: Never
      {{- with $.Values.runtime.imagePullSecrets }}
      imagePullSecrets:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
        seccompProfile:
          type: RuntimeDefault
      containers:
        - name: cleanup
          image: {{ include "deployment.image" (dict "root" $ "repository" (dig "image" "repository" "alpine/k8s" (dig "cleanup" "onUninstall" dict .Values.runtime)) "tag" (dig "image" "tag" "1.32.0" (dig "cleanup" "onUninstall" dict .Values.runtime)) "digest" (dig "image" "digest" "" (dig "cleanup" "onUninstall" dict .Values.runtime))) | quote }}
          imagePullPolicy: {{ dig "image" "pullPolicy" "IfNotPresent" (dig "cleanup" "onUninstall" dict .Values.runtime) }}
          securityContext:
            allowPrivilegeEscalation: false
            capabilities:
              drop: [ALL]
          command:
            - /bin/sh
            - -ec
            - |
              resource_name={{ include "deployment.remoteOperatorResourceName" . | quote }}
              identity_record={{ $identityRecordName | quote }}
              identity_initialized={{ $identityInitializedName | quote }}
              identity_completion={{ $identityCompletionName | quote }}
              identity_pvc={{ printf "%s-identity" $identityRecordName | quote }}
              lifecycle_capability={{ $lifecycleCapabilityName | quote }}
              remote_operator_enabled={{ .Values.remoteOperator.enabled | quote }}
              namespace={{ .Release.Namespace | quote }}
              release_name={{ .Release.Name | quote }}
              release_service={{ .Release.Service | quote }}
              release_id={{ include "deployment.remoteOperatorReleaseIdentity" . | quote }}

              field() {
                kubectl -n "$namespace" get "$1" "$2" -o "jsonpath=$3"
              }
              resource_exists() {
                resource_ref="$(kubectl -n "$namespace" get "$1" "$2" --ignore-not-found -o name)" || {
                  echo "Refusing cleanup: cannot determine whether $1 $namespace/$2 exists." >&2
                  exit 1
                }
                [ -n "$resource_ref" ]
              }
              require_field() {
                kind="$1"
                name="$2"
                path="$3"
                expected="$4"
                description="$5"
                actual="$(field "$kind" "$name" "$path")" || {
                  echo "Refusing cleanup: cannot read $kind $namespace/$name." >&2
                  exit 1
                }
                if [ "$actual" != "$expected" ]; then
                  echo "Refusing cleanup: $kind $namespace/$name has unexpected $description." >&2
                  exit 1
                fi
              }
              identity_initialized_phase=""
              validate_identity_initialized() {
                require_field configmap "$identity_initialized" '{.metadata.annotations.meta\.helm\.sh/release-name}' "$release_name" release-name
                require_field configmap "$identity_initialized" '{.metadata.annotations.meta\.helm\.sh/release-namespace}' "$namespace" release-namespace
                require_field configmap "$identity_initialized" '{.metadata.annotations.helm\.sh/resource-policy}' keep resource-policy
                require_field configmap "$identity_initialized" '{.metadata.labels.app\.kubernetes\.io/managed-by}' "$release_service" managed-by
                require_field configmap "$identity_initialized" '{.metadata.labels.app\.kubernetes\.io/instance}' "$release_name" instance
                require_field configmap "$identity_initialized" '{.metadata.labels.alien\.dev/remote-operator-release-id}' "$release_id" release-id
                require_field configmap "$identity_initialized" '{.data.version}' 1 version
                require_field configmap "$identity_initialized" '{.data.identityRecordName}' "$identity_record" identity-record-reference
                identity_initialized_phase="$(field configmap "$identity_initialized" '{.metadata.labels.alien\.dev/remote-operator-identity-phase}')" || {
                  echo "Refusing cleanup: cannot read configmap $namespace/$identity_initialized." >&2
                  exit 1
                }
                case "$identity_initialized_phase" in
                  pending)
                    require_field configmap "$identity_initialized" '{.immutable}' false immutability
                    ;;
                  initialized)
                    require_field configmap "$identity_initialized" '{.immutable}' true immutability
                    ;;
                  *)
                    echo "Refusing cleanup: configmap $namespace/$identity_initialized has an unknown identity phase." >&2
                    exit 1
                    ;;
                esac
              }
              owned_by_this_release() {
                kind="$1"
                name="$2"
                expected_instance="$3"
                actual_release="$(field "$kind" "$name" '{.metadata.annotations.meta\.helm\.sh/release-name}')" || {
                  echo "Refusing cleanup: cannot read $kind $namespace/$name." >&2
                  exit 1
                }
                actual_namespace="$(field "$kind" "$name" '{.metadata.annotations.meta\.helm\.sh/release-namespace}')" || {
                  echo "Refusing cleanup: cannot read $kind $namespace/$name." >&2
                  exit 1
                }
                actual_service="$(field "$kind" "$name" '{.metadata.labels.app\.kubernetes\.io/managed-by}')" || {
                  echo "Refusing cleanup: cannot read $kind $namespace/$name." >&2
                  exit 1
                }
                actual_instance="$(field "$kind" "$name" '{.metadata.labels.app\.kubernetes\.io/instance}')" || {
                  echo "Refusing cleanup: cannot read $kind $namespace/$name." >&2
                  exit 1
                }
                [ "$actual_release" = "$release_name" ] && [ "$actual_namespace" = "$namespace" ] && [ "$actual_service" = "$release_service" ] && [ "$actual_instance" = "$expected_instance" ]
              }
              if ! resource_exists configmap "$identity_record"; then
                if resource_exists configmap "$identity_completion"; then
                  echo "Refusing cleanup: completion record $namespace/$identity_completion exists without its identity record." >&2
                  exit 1
                fi
                if resource_exists deployment "$resource_name"; then
                  if [ "$remote_operator_enabled" = "true" ] && ! owned_by_this_release deployment "$resource_name" "$resource_name"; then
                    echo "Refusing cleanup: Deployment $namespace/$resource_name is not owned by this exact Helm release." >&2
                    exit 1
                  fi
                  if owned_by_this_release deployment "$resource_name" "$resource_name"; then
                    echo "Refusing cleanup: Remote Operator workload or identity storage remains without its identity record." >&2
                    exit 1
                  fi
                fi
                if resource_exists persistentvolumeclaim "$identity_pvc" && owned_by_this_release persistentvolumeclaim "$identity_pvc" "$resource_name"; then
                  echo "Refusing cleanup: Remote Operator workload or identity storage remains without its identity record." >&2
                  exit 1
                fi
                if resource_exists configmap "$identity_initialized"; then
                  validate_identity_initialized
                  if [ "$identity_initialized_phase" = "initialized" ]; then
                    echo "Refusing cleanup: initialized record $namespace/$identity_initialized exists without its identity record." >&2
                    exit 1
                  fi
                  kubectl -n "$namespace" delete configmap "$identity_initialized"
                fi
                if resource_exists configmap "$lifecycle_capability"; then
                  require_field configmap "$lifecycle_capability" '{.metadata.annotations.meta\.helm\.sh/release-name}' "$release_name" release-name
                  require_field configmap "$lifecycle_capability" '{.metadata.annotations.meta\.helm\.sh/release-namespace}' "$namespace" release-namespace
                  require_field configmap "$lifecycle_capability" '{.metadata.labels.app\.kubernetes\.io/managed-by}' "$release_service" managed-by
                  require_field configmap "$lifecycle_capability" '{.metadata.labels.app\.kubernetes\.io/instance}' "$release_name" instance
                  require_field configmap "$lifecycle_capability" '{.metadata.labels.alien\.dev/remote-operator-lifecycle-capability}' v2 lifecycle-capability
                  require_field configmap "$lifecycle_capability" '{.metadata.labels.alien\.dev/remote-operator-release-id}' "$release_id" release-id
                  require_field configmap "$lifecycle_capability" '{.immutable}' true immutability
                  require_field configmap "$lifecycle_capability" '{.data.version}' 2 version
                  kubectl -n "$namespace" delete configmap "$lifecycle_capability"
                fi
                echo "No Remote Operator identity record exists for this release; nothing to clean up."
                exit 0
              fi

              require_field configmap "$identity_record" '{.metadata.annotations.meta\.helm\.sh/release-name}' "$release_name" release-name
              require_field configmap "$identity_record" '{.metadata.annotations.meta\.helm\.sh/release-namespace}' "$namespace" release-namespace
              require_field configmap "$identity_record" '{.metadata.labels.app\.kubernetes\.io/managed-by}' "$release_service" managed-by
              require_field configmap "$identity_record" '{.metadata.labels.app\.kubernetes\.io/instance}' "$release_name" instance
              require_field configmap "$identity_record" '{.metadata.labels.alien\.dev/remote-operator-identity-record}' true identity-record
              require_field configmap "$identity_record" '{.metadata.labels.alien\.dev/remote-operator-release-id}' "$release_id" release-id
              require_field configmap "$identity_record" '{.immutable}' true immutability
              require_field configmap "$identity_record" '{.data.version}' 3 version

              if resource_exists configmap "$identity_initialized"; then
                validate_identity_initialized
              fi

              if resource_exists configmap "$identity_completion"; then
                require_field configmap "$identity_completion" '{.metadata.annotations.meta\.helm\.sh/release-name}' "$release_name" release-name
                require_field configmap "$identity_completion" '{.metadata.annotations.meta\.helm\.sh/release-namespace}' "$namespace" release-namespace
                require_field configmap "$identity_completion" '{.metadata.labels.app\.kubernetes\.io/managed-by}' "$release_service" managed-by
                require_field configmap "$identity_completion" '{.metadata.labels.app\.kubernetes\.io/instance}' "$release_name" instance
                require_field configmap "$identity_completion" '{.metadata.labels.alien\.dev/remote-operator-identity-phase}' complete identity-phase
                require_field configmap "$identity_completion" '{.metadata.labels.alien\.dev/remote-operator-release-id}' "$release_id" release-id
                require_field configmap "$identity_completion" '{.immutable}' true immutability
                require_field configmap "$identity_completion" '{.data.version}' 1 version
                require_field configmap "$identity_completion" '{.data.identityRecordName}' "$identity_record" identity-record-reference
              fi

              if resource_exists configmap "$lifecycle_capability"; then
                require_field configmap "$lifecycle_capability" '{.metadata.annotations.meta\.helm\.sh/release-name}' "$release_name" release-name
                require_field configmap "$lifecycle_capability" '{.metadata.annotations.meta\.helm\.sh/release-namespace}' "$namespace" release-namespace
                require_field configmap "$lifecycle_capability" '{.metadata.labels.app\.kubernetes\.io/managed-by}' "$release_service" managed-by
                require_field configmap "$lifecycle_capability" '{.metadata.labels.app\.kubernetes\.io/instance}' "$release_name" instance
                require_field configmap "$lifecycle_capability" '{.metadata.labels.alien\.dev/remote-operator-lifecycle-capability}' v2 lifecycle-capability
                require_field configmap "$lifecycle_capability" '{.metadata.labels.alien\.dev/remote-operator-release-id}' "$release_id" release-id
                require_field configmap "$lifecycle_capability" '{.immutable}' true immutability
                require_field configmap "$lifecycle_capability" '{.data.version}' 2 version
              fi

              if resource_exists deployment "$resource_name"; then
                require_field deployment "$resource_name" '{.metadata.annotations.meta\.helm\.sh/release-name}' "$release_name" release-name
                require_field deployment "$resource_name" '{.metadata.annotations.meta\.helm\.sh/release-namespace}' "$namespace" release-namespace
                require_field deployment "$resource_name" '{.metadata.labels.app\.kubernetes\.io/managed-by}' "$release_service" managed-by
                require_field deployment "$resource_name" '{.metadata.labels.app\.kubernetes\.io/instance}' "$resource_name" instance
              fi
              if resource_exists persistentvolumeclaim "$identity_pvc"; then
                require_field persistentvolumeclaim "$identity_pvc" '{.metadata.annotations.meta\.helm\.sh/release-name}' "$release_name" release-name
                require_field persistentvolumeclaim "$identity_pvc" '{.metadata.annotations.meta\.helm\.sh/release-namespace}' "$namespace" release-namespace
                require_field persistentvolumeclaim "$identity_pvc" '{.metadata.labels.app\.kubernetes\.io/managed-by}' "$release_service" managed-by
                require_field persistentvolumeclaim "$identity_pvc" '{.metadata.labels.app\.kubernetes\.io/instance}' "$resource_name" instance
              fi

              # Stop the exact release-owned workload first.
              kubectl -n "$namespace" delete deployment "$resource_name" --ignore-not-found=true --cascade=foreground --wait=false
              # Keep the validated identity record as the retry proof until the
              # durable volume is confirmed gone. Every earlier failure leaves
              # enough ownership evidence for a later uninstall retry.
              kubectl -n "$namespace" delete persistentvolumeclaim "$identity_pvc" --ignore-not-found=true --wait=false
              durable_delete_seconds_remaining=75
              while resource_exists deployment "$resource_name" || resource_exists persistentvolumeclaim "$identity_pvc"; do
                if [ "$durable_delete_seconds_remaining" -le 0 ]; then
                  echo "Refusing cleanup: timed out waiting for deployment $namespace/$resource_name and persistentvolumeclaim $namespace/$identity_pvc to be deleted." >&2
                  exit 1
                fi
                sleep 1
                durable_delete_seconds_remaining=$((durable_delete_seconds_remaining - 1))
              done
              kubectl -n "$namespace" delete configmap "$identity_completion" --ignore-not-found=true
              kubectl -n "$namespace" delete configmap "$identity_initialized" --ignore-not-found=true
              kubectl -n "$namespace" delete configmap "$lifecycle_capability" --ignore-not-found=true
              kubectl -n "$namespace" delete configmap "$identity_record" --ignore-not-found=true
{{- end }}
"#
    .to_string()
}

fn remote_operator_rollback_guard_tpl() -> String {
    r#"{{- /* Only a confirmed removal of a completed identity is a guard-free rollback target. */ -}}
{{- $identityCompletion := lookup "v1" "ConfigMap" .Release.Namespace (include "deployment.remoteOperatorIdentityCompletionName" .) }}
{{- if not (or .Values.remoteOperator.enabled (and (include "deployment.remoteOperatorRemovalConfirmed" .) $identityCompletion)) }}
apiVersion: batch/v1
kind: Job
metadata:
  name: {{ include "deployment.remoteOperatorRollbackGuardName" . }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
  annotations:
    "helm.sh/hook": pre-rollback
    "helm.sh/hook-weight": "-100"
    "helm.sh/hook-delete-policy": before-hook-creation,hook-succeeded,hook-failed
spec:
  backoffLimit: 0
  template:
    metadata:
      labels:
        {{- include "deployment.hookLabels" . | nindent 8 }}
    spec:
      serviceAccountName: {{ include "deployment.managerServiceAccountName" . }}
      restartPolicy: Never
      {{- with $.Values.runtime.imagePullSecrets }}
      imagePullSecrets:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
        seccompProfile:
          type: RuntimeDefault
      containers:
        - name: rollback-guard
          image: {{ include "deployment.image" (dict "root" $ "repository" (dig "image" "repository" "alpine/k8s" (dig "cleanup" "onUninstall" dict .Values.runtime)) "tag" (dig "image" "tag" "1.32.0" (dig "cleanup" "onUninstall" dict .Values.runtime)) "digest" (dig "image" "digest" "" (dig "cleanup" "onUninstall" dict .Values.runtime))) | quote }}
          imagePullPolicy: {{ dig "image" "pullPolicy" "IfNotPresent" (dig "cleanup" "onUninstall" dict .Values.runtime) }}
          securityContext:
            allowPrivilegeEscalation: false
            capabilities:
              drop: [ALL]
          command:
            - /bin/sh
            - -ec
            - |
              identity_completion={{ include "deployment.remoteOperatorIdentityCompletionName" . | quote }}
              identity_completion_resource="$(kubectl -n {{ .Release.Namespace | quote }} get configmap "$identity_completion" --ignore-not-found=true --output=name)"
              if [ -n "$identity_completion_resource" ]; then
                echo "Refusing rollback: the Remote Operator identity is complete, and this revision would disable it. To remove only the Remote Operator, upgrade with --set remoteOperator.enabled=false --set-string remoteOperator.confirmRemoval={{ .Release.Name }}" >&2
                exit 1
              fi
{{- end }}
"#
    .to_string()
}

/// Install notes naming the Kubernetes Secret each deployer secret goes into.
/// The Secret name carries the deployment's resource prefix, which the chart
/// does not know, so the notes give the vault key and point to the deployment
/// status for the full name.
fn management_url_notes_tpl() -> String {
    r#"{{- $managementUrl := include "deployment.managementUrl" . }}
{{- if and $managementUrl (not (hasPrefix "https://" (lower $managementUrl))) }}
WARNING: the management URL {{ $managementUrl }} is not https. The Operator sends its deployment token to it in clear text. Set management.url (or management.defaultUrl) to the manager's https:// address.
{{- end }}
"#
    .to_string()
}

fn deployer_secret_notes_tpl(stack: &Stack) -> Option<String> {
    // Manager-served charts use the original release stack, before preflights.
    // Its input definitions describe possible slots; deployment status determines
    // which still need a value.
    let inputs: Vec<_> = stack
        .inputs()
        .iter()
        .filter(|input| is_deployer_secret_input(input) && input.applies_to(Platform::Kubernetes))
        .collect();
    if inputs.is_empty() {
        return None;
    }
    let mut notes = String::from(
        "This release reads these secrets from Kubernetes Secrets you create in namespace \
         {{ .Release.Namespace }}. They are not Helm values: their values never pass through \
         Helm or the deployment's control plane.\n",
    );
    for input in inputs {
        let label = input.label.trim();
        let requirement = if input.required {
            Some("required; workloads that read it wait until it exists")
        } else if label.to_ascii_lowercase().ends_with("(optional)") {
            // The label already says so.
            None
        } else {
            Some("optional")
        };
        let heading = match requirement {
            Some(requirement) => format!("{label} ({requirement})"),
            None => label.to_string(),
        };
        notes.push_str(&format!(
            "  - {heading}: deployer-secrets vault key {}\n",
            alien_core::deployer_secret_vault_key(&input.id),
        ));
    }
    notes.push_str(&format!(
        "The deployment status shows which inputs need values and each Secret's name. Create one with:\n  kubectl create \
         secret generic <name> --namespace {{{{ .Release.Namespace }}}} --from-literal={}='{}'\n",
        alien_core::vault_naming::KUBERNETES_SECRET_VALUE_KEY,
        alien_core::DEPLOYER_SECRET_VALUE_PLACEHOLDER,
    ));
    Some(notes)
}

fn remote_operator_removal_notes_tpl() -> String {
    r#"{{- if include "deployment.remoteOperatorRemovalConfirmed" . }}
{{- $identityRecordName := include "deployment.remoteOperatorIdentityRecordName" . }}
{{- $identityInitializedName := include "deployment.remoteOperatorIdentityInitializedName" . }}
{{- $identityCompletionName := include "deployment.remoteOperatorIdentityCompletionName" . }}
Remote Operator was removed from release {{ .Release.Name }}. The other workloads in this release are unchanged.

Kept in namespace {{ .Release.Namespace }} so the Remote Operator can be restored or its registration retired:
  - PersistentVolumeClaim {{ $identityRecordName }}-identity (the Remote Operator identity)
  - ConfigMaps {{ $identityRecordName }}, {{ $identityInitializedName }}, {{ $identityCompletionName }} (identity records)
{{- with .Values.remoteOperator.existingSecret.name }}
  - Secret {{ . }} (credentials created by setup; this chart does not manage it)
{{- end }}

Keep remoteOperator.confirmRemoval={{ .Release.Name }} on later upgrades while the Remote Operator stays removed.

To restore the Remote Operator with the same identity, upgrade with:
  --set remoteOperator.enabled=true --set-string remoteOperator.confirmRemoval=
and the same remoteOperator.existingSecret values.

To delete the kept identity permanently (restoring then requires the first-time setup again):
  kubectl --namespace {{ .Release.Namespace }} delete persistentvolumeclaim {{ $identityRecordName }}-identity
  kubectl --namespace {{ .Release.Namespace }} delete configmap {{ $identityRecordName }} {{ $identityInitializedName }} {{ $identityCompletionName }}
Uninstalling the release also deletes them.
{{- end }}
"#
    .to_string()
}

fn remote_operator_values() -> &'static str {
    r#"
remoteOperator:
  enabled: false
  # Must match Helm's Kubernetes history backend. Set to configmap when
  # HELM_DRIVER=configmap. The SQL backend is unsupported.
  helmHistoryBackend: secret
  # Created by the one-time setup flow, not by Helm. It must contain
  # sync-token and encryption-key.
  existingSecret:
    name: ""
    # Lowercase SHA-256 of the decoded encryption-key. Setup records this
    # non-secret fingerprint so token rotation cannot replace the identity.
    encryptionKeySha256: ""
  # Set true only for the first upgrade that enables Remote Operator after the
  # required disabled install/upgrade, then immediately persist false.
  bootstrapIdentity: false
  # Set to this release's name together with enabled: false to remove the
  # Remote Operator from an existing release. Its identity volume and records
  # are kept. Keep it set while the Operator stays removed; clear it to enable.
  confirmRemoval: ""
  syncTokenRevision: 0
  # Rollout marker for a rotated setup-owned node collector token.
  collectorTokenRevision: ""
  serviceAccountAnnotations: {}
  podLabels: {}
  # Set false to render nothing of the cluster-enforced workload restart: no admission policy or
  # binding (cluster-scoped), no probe objects in `default`, and no workload `patch` grant. For an
  # install whose installer is only an admin of the install namespace. A restart operation is then
  # refused with an error saying it is not available.
  workloadRestartPolicy: true
"#
}

fn remote_operator_values_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "enabled",
            "helmHistoryBackend",
            "existingSecret",
            "bootstrapIdentity",
            "syncTokenRevision",
            "collectorTokenRevision",
            "serviceAccountAnnotations",
            "podLabels"
        ],
        "properties": {
            "enabled": { "type": "boolean" },
            "helmHistoryBackend": {
                "type": "string",
                "enum": ["secret", "configmap"]
            },
            "bootstrapIdentity": { "type": "boolean" },
            "confirmRemoval": { "type": "string" },
            "existingSecret": {
                "type": "object",
                "additionalProperties": false,
                "required": ["name", "encryptionKeySha256"],
                "properties": {
                    "name": {
                        "type": "string",
                        "maxLength": 253
                    },
                    "encryptionKeySha256": {
                        "type": "string",
                        "maxLength": 64
                    }
                }
            },
            "syncTokenRevision": { "type": "integer", "minimum": 0 },
            "collectorTokenRevision": {
                "description": "Node collector credential rollout marker; ignored in podApi mode.",
                "type": "string",
                "maxLength": 64,
                "pattern": "^$|^[0-9a-f]{64}$"
            },
            "serviceAccountAnnotations": {
                "type": "object",
                "additionalProperties": { "type": "string" }
            },
            "workloadRestartPolicy": { "type": "boolean" },
            "podLabels": {
                "type": "object",
                "propertyNames": {
                    "not": {
                        "enum": ["app.kubernetes.io/name", "app.kubernetes.io/instance", "alien.dev/log-collector-exclude"]
                    }
                },
                "additionalProperties": { "type": "string" }
            }
        },
        "allOf": [{
            "if": {
                "properties": { "enabled": { "const": true } },
                "required": ["enabled"]
            },
            "then": {
                "properties": {
                    "existingSecret": {
                        "properties": {
                            "name": {
                                "minLength": 1,
                                "pattern": "^[a-z0-9]([-.a-z0-9]*[a-z0-9])?$"
                            },
                            "encryptionKeySha256": {
                                "minLength": 64,
                                "pattern": "^[0-9a-f]{64}$"
                            }
                        }
                    }
                }
            }
        }]
    })
}

fn remote_operator_checks_tpl() -> String {
    r#"{{- $secretName := include "deployment.remoteOperatorCredentialsSecretName" . | trim -}}
{{- $expectedEncryptionKeySha256 := include "deployment.remoteOperatorEncryptionKeySha256" . | trim -}}
{{- $confirmRemoval := default "" .Values.remoteOperator.confirmRemoval | toString -}}
{{- if and .Values.remoteOperator.enabled $confirmRemoval -}}
  {{- fail "remoteOperator.confirmRemoval must be empty when Remote Operator is enabled. Set remoteOperator.confirmRemoval to an empty string to restore the Remote Operator." -}}
{{- end -}}
{{- if and $confirmRemoval (ne $confirmRemoval .Release.Name) -}}
  {{- fail (printf "remoteOperator.confirmRemoval is %q, but this release is %q. Set it to the exact release name to remove the Remote Operator." $confirmRemoval .Release.Name) -}}
{{- end -}}
{{- if and .Release.IsInstall .Values.remoteOperator.enabled -}}
  {{- fail "Remote Operator cannot be enabled on the initial Helm install. Install once with remoteOperator.enabled=false so Helm records a rollback-guarded Kubernetes history revision, then enable it in an upgrade with remoteOperator.bootstrapIdentity=true." -}}
{{- end -}}
{{- if and .Release.IsUpgrade .Values.remoteOperator.enabled -}}
{{- $cleanupName := include "deployment.remoteOperatorCleanupName" . -}}
{{- $identityRecordName := include "deployment.remoteOperatorIdentityRecordName" . -}}
{{- $identityInitializedName := include "deployment.remoteOperatorIdentityInitializedName" . -}}
{{- $identityCompletionName := include "deployment.remoteOperatorIdentityCompletionName" . -}}
{{- $lifecycleCapabilityName := include "deployment.remoteOperatorLifecycleCapabilityName" . -}}
{{- $cleanupServiceAccount := lookup "v1" "ServiceAccount" .Release.Namespace $cleanupName -}}
{{- $cleanupRole := lookup "rbac.authorization.k8s.io/v1" "Role" .Release.Namespace $cleanupName -}}
{{- $cleanupRoleBinding := lookup "rbac.authorization.k8s.io/v1" "RoleBinding" .Release.Namespace $cleanupName -}}
{{- if not (and $cleanupServiceAccount $cleanupRole $cleanupRoleBinding) -}}
  {{- fail "Remote Operator cleanup authority is absent or does not match this exact Helm release. Perform one successful disabled bridge upgrade before enabling Remote Operator." -}}
{{- end -}}
{{- $cleanupAuthority := dict "valid" true -}}
{{- range $resource := list $cleanupServiceAccount $cleanupRole $cleanupRoleBinding -}}
  {{- $annotations := default dict $resource.metadata.annotations -}}
  {{- $labels := default dict $resource.metadata.labels -}}
  {{- if or (ne $resource.metadata.name $cleanupName) (ne $resource.metadata.namespace $.Release.Namespace) (ne (index $annotations "meta.helm.sh/release-name") $.Release.Name) (ne (index $annotations "meta.helm.sh/release-namespace") $.Release.Namespace) (ne (index $labels "app.kubernetes.io/managed-by") $.Release.Service) (ne (index $labels "app.kubernetes.io/instance") $.Release.Name) (hasKey $annotations "helm.sh/hook") -}}
    {{- $_ := set $cleanupAuthority "valid" false -}}
  {{- end -}}
{{- end -}}
{{- $expectedCleanupRoleRules := list
  (dict "apiGroups" (list "") "resources" (list "configmaps") "resourceNames" (list $identityRecordName $identityInitializedName $identityCompletionName $lifecycleCapabilityName) "verbs" (list "get" "delete"))
  (dict "apiGroups" (list "") "resources" (list "persistentvolumeclaims") "resourceNames" (list (printf "%s-identity" $identityRecordName)) "verbs" (list "get" "delete"))
  (dict "apiGroups" (list "apps") "resources" (list "deployments") "resourceNames" (list $identityRecordName) "verbs" (list "get" "delete"))
-}}
{{- if or (not (get $cleanupAuthority "valid")) (ne (toJson (default list $cleanupRole.rules)) (toJson $expectedCleanupRoleRules)) -}}
  {{- fail "Remote Operator cleanup authority is absent or does not match this exact Helm release. Perform one successful disabled bridge upgrade before enabling Remote Operator." -}}
{{- end -}}
{{- $cleanupSubjects := default list $cleanupRoleBinding.subjects -}}
{{- if ne (len $cleanupSubjects) 1 -}}
  {{- fail "Remote Operator cleanup authority is absent or does not match this exact Helm release. Perform one successful disabled bridge upgrade before enabling Remote Operator." -}}
{{- end -}}
{{- $cleanupSubject := index $cleanupSubjects 0 -}}
{{- $cleanupRoleRef := default dict $cleanupRoleBinding.roleRef -}}
{{- if or (ne $cleanupSubject.kind "ServiceAccount") (ne $cleanupSubject.name $cleanupName) (ne $cleanupSubject.namespace .Release.Namespace) (ne $cleanupRoleRef.apiGroup "rbac.authorization.k8s.io") (ne $cleanupRoleRef.kind "Role") (ne $cleanupRoleRef.name $cleanupName) -}}
  {{- fail "Remote Operator cleanup authority is absent or does not match this exact Helm release. Perform one successful disabled bridge upgrade before enabling Remote Operator." -}}
{{- end -}}
{{- end -}}
{{- if .Values.remoteOperator.enabled -}}
{{- if not (include "deployment.managementUrl" .) -}}
  {{- fail "management.url is required when Remote Operator is enabled." -}}
{{- end -}}
{{- $expected := include "deployment.remoteOperatorAccessRequestCrd" . | fromYaml -}}
{{- $existing := lookup "apiextensions.k8s.io/v1" "CustomResourceDefinition" "" $expected.metadata.name -}}
{{- if $existing -}}
  {{- range $spec := list $expected.spec $existing.spec -}}
    {{- $_ := set $spec.names "listKind" (default (printf "%sList" $spec.names.kind) $spec.names.listKind) -}}
    {{- $_ := set $spec "conversion" (default (dict "strategy" "None") $spec.conversion) -}}
    {{- $_ := set $spec "preserveUnknownFields" (default false $spec.preserveUnknownFields) -}}
  {{- end -}}
  {{- if ne (toJson $expected.spec) (toJson $existing.spec) -}}
    {{- fail "The shared access-request CRD differs from this reviewed chart. Ask the cluster administrator to review compatibility before changing it; this release will not adopt, upgrade, or delete the CRD." -}}
  {{- end -}}
{{- end -}}
{{- $secretName = required "remoteOperator.existingSecret.name is required when Remote Operator is enabled" $secretName -}}
{{- $expectedEncryptionKeySha256 = required "remoteOperator.existingSecret.encryptionKeySha256 is required when Remote Operator is enabled" $expectedEncryptionKeySha256 -}}
{{- $credentials := lookup "v1" "Secret" .Release.Namespace $secretName -}}
{{- if not $credentials -}}
  {{- fail (printf "Remote Operator credentials Secret %s/%s is missing. Create it through the setup flow before installing this release." .Release.Namespace $secretName) -}}
{{- end -}}
{{- if not (and (hasKey $credentials.data "sync-token") (hasKey $credentials.data "encryption-key")) -}}
  {{- fail "The Remote Operator credentials Secret must contain sync-token and encryption-key." -}}
{{- end -}}
{{- $syncToken := index $credentials.data "sync-token" | b64dec -}}
{{- $encryptionKey := index $credentials.data "encryption-key" | b64dec -}}
{{- if or (empty $syncToken) (empty $encryptionKey) -}}
  {{- fail "The Remote Operator credentials Secret must contain non-empty sync-token and encryption-key values." -}}
{{- end -}}
{{- $actualEncryptionKeySha256 := $encryptionKey | sha256sum -}}
{{- if ne $actualEncryptionKeySha256 $expectedEncryptionKeySha256 -}}
  {{- fail (printf "Remote Operator credentials Secret %s/%s has encryption-key SHA-256 %s, but setup recorded %s. Refusing identity replacement; restore the original encryption-key." .Release.Namespace $secretName $actualEncryptionKeySha256 $expectedEncryptionKeySha256) -}}
{{- end -}}
{{- if and .Values.logCollector.enabled (eq (default "nodeAgent" .Values.logCollector.mode) "nodeAgent") -}}
  {{- if not (hasKey $credentials.data "collector-token") -}}
    {{- fail "The Remote Operator credentials Secret must contain collector-token for nodeAgent logging." -}}
  {{- end -}}
  {{- if empty (index $credentials.data "collector-token" | b64dec) -}}
    {{- fail "The Remote Operator credentials Secret must contain a non-empty collector-token for nodeAgent logging." -}}
  {{- end -}}
{{- end -}}
{{- end -}}
{{- if or .Release.IsInstall .Release.IsUpgrade -}}
{{- $identityRecordName := include "deployment.remoteOperatorIdentityRecordName" . -}}
{{- $identityInitializedName := include "deployment.remoteOperatorIdentityInitializedName" . -}}
{{- $identityCompletionName := include "deployment.remoteOperatorIdentityCompletionName" . -}}
{{- $lifecycleCapabilityName := include "deployment.remoteOperatorLifecycleCapabilityName" . -}}
{{- $identityRecord := lookup "v1" "ConfigMap" .Release.Namespace $identityRecordName -}}
{{- $identityInitialized := lookup "v1" "ConfigMap" .Release.Namespace $identityInitializedName -}}
{{- $identityCompletion := lookup "v1" "ConfigMap" .Release.Namespace $identityCompletionName -}}
{{- $lifecycleCapability := lookup "v1" "ConfigMap" .Release.Namespace $lifecycleCapabilityName -}}
{{- if and .Release.IsInstall (or $identityRecord $identityInitialized $identityCompletion $lifecycleCapability) -}}
  {{- fail "Retained Remote Operator lifecycle records already exist for this release name. Refusing reinstall; complete the explicit cleanup lifecycle before reusing the name." -}}
{{- end -}}
{{- if $lifecycleCapability -}}
  {{- $capabilityAnnotations := default dict $lifecycleCapability.metadata.annotations -}}
  {{- $capabilityLabels := default dict $lifecycleCapability.metadata.labels -}}
  {{- $capabilityData := default dict $lifecycleCapability.data -}}
  {{- if or (ne (index $capabilityAnnotations "meta.helm.sh/release-name") .Release.Name) (ne (index $capabilityAnnotations "meta.helm.sh/release-namespace") .Release.Namespace) (ne (index $capabilityLabels "app.kubernetes.io/managed-by") .Release.Service) (ne (index $capabilityLabels "app.kubernetes.io/instance") .Release.Name) (ne (index $capabilityLabels "alien.dev/remote-operator-lifecycle-capability") "v2") (ne (index $capabilityLabels "alien.dev/remote-operator-release-id") (include "deployment.remoteOperatorReleaseIdentity" .)) (not (default false $lifecycleCapability.immutable)) (ne (len $capabilityData) 2) (ne (index $capabilityData "version") "2") (not (hasKey $capabilityData "firstGuardRevision")) -}}
    {{- fail (printf "ConfigMap %s/%s does not match the immutable lifecycle-capability contract owned by this exact Helm release. Refusing adoption." .Release.Namespace $lifecycleCapabilityName) -}}
  {{- end -}}
  {{- $firstGuardRevision := int (index $capabilityData "firstGuardRevision") -}}
  {{- if or (lt $firstGuardRevision 1) (gt $firstGuardRevision (int .Release.Revision)) -}}
    {{- fail (printf "ConfigMap %s/%s records invalid first guard revision %d. Refusing adoption." .Release.Namespace $lifecycleCapabilityName $firstGuardRevision) -}}
  {{- end -}}
  {{- if and .Release.IsUpgrade .Values.remoteOperator.enabled -}}
    {{- $historyState := dict "records" 0 -}}
    {{- $historyStore := dict -}}
    {{- if eq .Values.remoteOperator.helmHistoryBackend "secret" -}}
      {{- $historyStore = lookup "v1" "Secret" .Release.Namespace "" -}}
    {{- else -}}
      {{- $historyStore = lookup "v1" "ConfigMap" .Release.Namespace "" -}}
    {{- end -}}
    {{- range $historyRecord := default (list) (get $historyStore "items") -}}
      {{- $historyLabels := default dict $historyRecord.metadata.labels -}}
      {{- if and (eq (default "" (index $historyLabels "owner")) "helm") (eq (default "" (index $historyLabels "name")) $.Release.Name) -}}
        {{- $_ := set $historyState "records" (add1 (int (get $historyState "records"))) -}}
        {{- $historyRevision := int (default "0" (index $historyLabels "version")) -}}
        {{- if lt $historyRevision $firstGuardRevision -}}
          {{- fail (printf "Helm revision %d predates the Remote Operator rollback guard introduced at revision %d. Remove every older stored revision (for example, perform a disabled bridge upgrade with --history-max 1) before enabling Remote Operator." $historyRevision $firstGuardRevision) -}}
        {{- end -}}
      {{- end -}}
    {{- end -}}
    {{- if eq (int (get $historyState "records")) 0 -}}
      {{- fail (printf "Remote Operator lifecycle protection found no records for this release in the configured %s Helm history backend. Ensure remoteOperator.helmHistoryBackend matches HELM_DRIVER. The Helm SQL storage backend is unsupported; migrate to a Kubernetes storage backend and prune every pre-guard revision before enabling." .Values.remoteOperator.helmHistoryBackend) -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- if and .Release.IsUpgrade .Values.remoteOperator.enabled (not $lifecycleCapability) -}}
  {{- fail "This release predates the Remote Operator rollback guard. Upgrade once with remoteOperator.enabled=false before first enable so the previous revision can reject an unsafe rollback." -}}
{{- end -}}
{{- if $identityRecord -}}
  {{- $recordAnnotations := default dict $identityRecord.metadata.annotations -}}
  {{- $recordLabels := default dict $identityRecord.metadata.labels -}}
  {{- $recordData := default dict $identityRecord.data -}}
  {{- if or (ne (index $recordAnnotations "meta.helm.sh/release-name") .Release.Name) (ne (index $recordAnnotations "meta.helm.sh/release-namespace") .Release.Namespace) (ne (index $recordAnnotations "helm.sh/hook") "pre-install,pre-upgrade") (ne (index $recordAnnotations "helm.sh/hook-weight") "-100") (ne (index $recordAnnotations "helm.sh/resource-policy") "keep") (ne (index $recordLabels "app.kubernetes.io/managed-by") .Release.Service) (ne (index $recordLabels "app.kubernetes.io/instance") .Release.Name) (ne (index $recordLabels "alien.dev/remote-operator-identity-record") "true") (ne (index $recordLabels "alien.dev/remote-operator-identity-phase") "prepared") (ne (index $recordLabels "alien.dev/remote-operator-release-id") (include "deployment.remoteOperatorReleaseIdentity" .)) (not (default false $identityRecord.immutable)) (ne (len $recordData) 3) (ne (index $recordData "version") "3") (not (hasKey $recordData "credentialsSecretName")) (not (hasKey $recordData "encryptionKeySha256")) -}}
    {{- fail (printf "ConfigMap %s/%s does not match the immutable prepared identity-record contract owned by this exact Helm release. Refusing adoption." .Release.Namespace $identityRecordName) -}}
  {{- end -}}
  {{- if .Values.remoteOperator.enabled -}}
    {{- $recordedSecretName := default "" (index $recordData "credentialsSecretName") -}}
    {{- $recordedEncryptionKeySha256 := default "" (index $recordData "encryptionKeySha256") -}}
    {{- if ne $recordedSecretName $secretName -}}
      {{- fail (printf "Remote Operator identity record %s/%s pins credentials Secret %s, not %s. Refusing identity replacement; sync-token rotation must keep the original Secret name." .Release.Namespace $identityRecordName $recordedSecretName $secretName) -}}
    {{- end -}}
    {{- if ne $recordedEncryptionKeySha256 $expectedEncryptionKeySha256 -}}
      {{- fail (printf "Remote Operator identity record %s/%s pins encryption-key SHA-256 %s, not %s. Refusing identity replacement; sync-token rotation must keep the original encryption-key." .Release.Namespace $identityRecordName $recordedEncryptionKeySha256 $expectedEncryptionKeySha256) -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- if $identityInitialized -}}
  {{- $initializedAnnotations := default dict $identityInitialized.metadata.annotations -}}
  {{- $initializedLabels := default dict $identityInitialized.metadata.labels -}}
  {{- $initializedData := default dict $identityInitialized.data -}}
  {{- $initializedPhase := default "" (index $initializedLabels "alien.dev/remote-operator-identity-phase") -}}
  {{- $initializedImmutable := default false $identityInitialized.immutable -}}
  {{- $initializedPhaseValid := or (and (eq $initializedPhase "pending") (not $initializedImmutable)) (and (eq $initializedPhase "initialized") $initializedImmutable) -}}
  {{- if or (ne (index $initializedAnnotations "meta.helm.sh/release-name") .Release.Name) (ne (index $initializedAnnotations "meta.helm.sh/release-namespace") .Release.Namespace) (ne (index $initializedAnnotations "helm.sh/resource-policy") "keep") (ne (index $initializedLabels "app.kubernetes.io/managed-by") .Release.Service) (ne (index $initializedLabels "app.kubernetes.io/instance") .Release.Name) (not $initializedPhaseValid) (ne (index $initializedLabels "alien.dev/remote-operator-release-id") (include "deployment.remoteOperatorReleaseIdentity" .)) (ne (len $initializedData) 2) (ne (index $initializedData "version") "1") (not (hasKey $initializedData "identityRecordName")) -}}
    {{- fail (printf "ConfigMap %s/%s does not match the pending-or-initialized identity contract owned by this exact Helm release. Refusing adoption." .Release.Namespace $identityInitializedName) -}}
  {{- end -}}
  {{- if not $identityRecord -}}
    {{- fail (printf "Remote Operator initialization record %s/%s exists without identity record %s. Restore the retained identity record before retrying." .Release.Namespace $identityInitializedName $identityRecordName) -}}
  {{- end -}}
  {{- if ne (default "" (index $initializedData "identityRecordName")) $identityRecordName -}}
    {{- fail (printf "Remote Operator initialization record %s/%s does not reference identity record %s. Refusing adoption." .Release.Namespace $identityInitializedName $identityRecordName) -}}
  {{- end -}}
{{- end -}}
{{- if $identityCompletion -}}
  {{- if .Release.IsInstall -}}
    {{- fail (printf "ConfigMap %s/%s records a completed Remote Operator identity from an earlier release. Refusing reinstall even when stale Helm ownership metadata names this release." .Release.Namespace $identityCompletionName) -}}
  {{- end -}}
  {{- $completionAnnotations := default dict $identityCompletion.metadata.annotations -}}
  {{- $completionLabels := default dict $identityCompletion.metadata.labels -}}
  {{- $completionData := default dict $identityCompletion.data -}}
  {{- if or (ne (index $completionAnnotations "meta.helm.sh/release-name") .Release.Name) (ne (index $completionAnnotations "meta.helm.sh/release-namespace") .Release.Namespace) (ne (index $completionAnnotations "helm.sh/hook") "post-install,post-upgrade") (ne (index $completionAnnotations "helm.sh/hook-weight") "100") (ne (index $completionAnnotations "helm.sh/resource-policy") "keep") (ne (index $completionLabels "app.kubernetes.io/managed-by") .Release.Service) (ne (index $completionLabels "app.kubernetes.io/instance") .Release.Name) (ne (index $completionLabels "alien.dev/remote-operator-identity-phase") "complete") (ne (index $completionLabels "alien.dev/remote-operator-release-id") (include "deployment.remoteOperatorReleaseIdentity" .)) (not (default false $identityCompletion.immutable)) (ne (len $completionData) 2) (ne (index $completionData "version") "1") (not (hasKey $completionData "identityRecordName")) -}}
    {{- fail (printf "ConfigMap %s/%s does not match the immutable completion-record contract owned by this exact Helm release. Refusing adoption." .Release.Namespace $identityCompletionName) -}}
  {{- end -}}
  {{- if not $identityRecord -}}
    {{- fail (printf "Remote Operator completion record %s/%s exists without identity record %s. Restore the retained identity record before retrying." .Release.Namespace $identityCompletionName $identityRecordName) -}}
  {{- end -}}
  {{- if not $identityInitialized -}}
    {{- fail (printf "Remote Operator completion record %s/%s exists without initialization record %s. Restore the retained initialization record before retrying." .Release.Namespace $identityCompletionName $identityInitializedName) -}}
  {{- end -}}
  {{- if ne (default "" (index (default dict $identityInitialized.metadata.labels) "alien.dev/remote-operator-identity-phase")) "initialized" -}}
    {{- fail (printf "Remote Operator completion record %s/%s requires a successfully initialized identity record %s." .Release.Namespace $identityCompletionName $identityInitializedName) -}}
  {{- end -}}
  {{- if ne (default "" (index $completionData "identityRecordName")) $identityRecordName -}}
    {{- fail (printf "Remote Operator completion record %s/%s does not reference identity record %s. Refusing adoption." .Release.Namespace $identityCompletionName $identityRecordName) -}}
  {{- end -}}
{{- end -}}
{{- $preparedIdentity := and $identityRecord (not $identityCompletion) -}}
{{- $preparedRetry := and .Values.remoteOperator.enabled $preparedIdentity -}}
{{- $identityState := dict "managedResourceExists" false "otherManagedResourceExists" false "identityMissing" false -}}
{{- if or .Values.remoteOperator.enabled $identityRecord $identityInitialized $identityCompletion -}}
{{- range $document := splitList "\n---\n" (include "deployment.remoteOperatorResources" .) -}}
  {{- $resource := fromYaml $document -}}
  {{- if and $resource $resource.kind $resource.metadata.name -}}
    {{- $lookupNamespace := default "" $resource.metadata.namespace -}}
    {{- $current := lookup $resource.apiVersion $resource.kind $lookupNamespace $resource.metadata.name -}}
    {{- if $current -}}
      {{- if or $.Values.remoteOperator.enabled $.Release.IsUpgrade -}}
      {{- $annotations := default dict $current.metadata.annotations -}}
      {{- $labels := default dict $current.metadata.labels -}}
      {{- if or (ne (index $annotations "meta.helm.sh/release-name") $.Release.Name) (ne (index $annotations "meta.helm.sh/release-namespace") $.Release.Namespace) (ne (index $labels "app.kubernetes.io/managed-by") $.Release.Service) -}}
        {{- fail (printf "%s %s/%s is not owned by this exact Helm release. Refusing adoption." $resource.kind $lookupNamespace $resource.metadata.name) -}}
      {{- end -}}
      {{- $_ := set $identityState "managedResourceExists" true -}}
      {{- if ne $resource.kind "PersistentVolumeClaim" -}}
        {{- $_ := set $identityState "otherManagedResourceExists" true -}}
      {{- end -}}
      {{- end -}}
    {{- else if and $.Values.remoteOperator.enabled (eq $resource.kind "PersistentVolumeClaim") -}}
      {{- $_ := set $identityState "identityMissing" true -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- end -}}

{{- if and .Release.IsInstall .Values.remoteOperator.enabled (get $identityState "managedResourceExists") (not $preparedRetry) -}}
  {{- fail "Remote Operator managed resources already exist before install. Refusing adoption without an exact prepared identity retry." -}}
{{- end -}}
{{- if and $preparedRetry (get $identityState "otherManagedResourceExists") -}}
  {{- fail "A prepared Remote Operator retry may reuse only its exact-release owned retained identity PVC. Refusing adoption of another managed resource." -}}
{{- end -}}
{{- $safePreparedRollback := and (not .Values.remoteOperator.enabled) $preparedIdentity -}}
{{- if and .Release.IsUpgrade (not .Values.remoteOperator.enabled) (or $identityRecord $identityInitialized $identityCompletion (get $identityState "managedResourceExists")) (not $safePreparedRollback) (not (include "deployment.remoteOperatorRemovalConfirmed" .)) -}}
  {{- fail (printf "Disabling Remote Operator on an existing release deletes its workload and permissions. To remove only the Remote Operator and keep its identity volume, upgrade with --set remoteOperator.enabled=false --set-string remoteOperator.confirmRemoval=%s" .Release.Name) -}}
{{- end -}}
{{- if and .Release.IsUpgrade .Values.remoteOperator.enabled (get $identityState "managedResourceExists") (not $identityRecord) -}}
  {{- fail "Remote Operator managed resources exist without the retained identity record. Refusing adoption; restore the original identity record before retrying." -}}
{{- end -}}
{{- if and .Release.IsUpgrade .Values.remoteOperator.enabled .Values.remoteOperator.bootstrapIdentity $identityCompletion -}}
  {{- fail "remoteOperator.bootstrapIdentity has already been consumed by this release. Set it to false; the retained completion record prevents replacement after total workload deletion." -}}
{{- end -}}
{{- if and .Release.IsUpgrade .Values.remoteOperator.enabled (get $identityState "identityMissing") (or $identityInitialized $identityCompletion) -}}
  {{- fail "The Remote Operator identity volume is missing from a partial installation. Restore it; an upgrade must not bootstrap a replacement identity." -}}
{{- end -}}
{{- if and .Release.IsUpgrade .Values.remoteOperator.enabled (get $identityState "identityMissing") (not $preparedRetry) (not .Values.remoteOperator.bootstrapIdentity) -}}
  {{- fail "The Remote Operator identity volume is missing. Use the explicit first-enable bootstrap flow; an ordinary upgrade must not create a replacement identity." -}}
{{- end -}}
{{- end -}}
"#
    .to_string()
}

pub fn generate_operator_manifest(options: OperatorManifestOptions<'_>) -> Result<String> {
    generate_operator_manifest_inner(options, None, None, None, None, None, None, false)
}

/// Generate a standalone Operator manifest carrying an exact image receipt.
pub fn generate_operator_manifest_with_image_identity(
    options: OperatorManifestOptions<'_>,
    image_identity: OperatorImageIdentityOptions<'_>,
) -> Result<String> {
    generate_operator_manifest_inner(
        options,
        None,
        None,
        None,
        None,
        None,
        Some(image_identity),
        false,
    )
}

/// Render a Remote Operator for inclusion in a product Helm chart.
pub fn generate_product_operator_manifest(
    options: ProductOperatorManifestOptions<'_>,
) -> Result<String> {
    generate_product_operator_manifest_with_identity_marker(options, None, None, None, false)
}

/// Render a product Remote Operator manifest carrying an exact image receipt.
pub fn generate_product_operator_manifest_with_image_identity(
    options: ProductOperatorManifestOptions<'_>,
    image_identity: OperatorImageIdentityOptions<'_>,
) -> Result<String> {
    generate_product_operator_manifest_with_identity_marker(
        options,
        None,
        None,
        Some(image_identity),
        false,
    )
}

/// `dynamic_containers` binds the dynamic container Role. Only a product chart
/// passes `true`: it must still reconcile saved workloads after a release
/// withdraws image approvals. A standalone Remote Operator has no installed
/// release that could approve an image, so it never receives this access.
fn generate_product_operator_manifest_with_identity_marker(
    options: ProductOperatorManifestOptions<'_>,
    identity_initialized_config_map: Option<&str>,
    log_collector_name: Option<&str>,
    image_identity: Option<OperatorImageIdentityOptions<'_>>,
    dynamic_containers: bool,
) -> Result<String> {
    generate_operator_manifest_inner(
        options.manifest,
        Some(options.credentials_secret_name),
        Some(options.credentials_encryption_key_sha256),
        options.resource_name,
        identity_initialized_config_map,
        log_collector_name,
        image_identity,
        dynamic_containers,
    )
}

fn generate_operator_manifest_inner(
    options: OperatorManifestOptions<'_>,
    credentials_secret_name: Option<&str>,
    credentials_encryption_key_sha256: Option<&str>,
    resource_name: Option<&str>,
    identity_initialized_config_map: Option<&str>,
    log_collector_name: Option<&str>,
    image_identity: Option<OperatorImageIdentityOptions<'_>>,
    dynamic_containers: bool,
) -> Result<String> {
    if options
        .stack_settings
        .is_some_and(|settings| settings.signing.is_some())
    {
        return Err(AlienError::new(ErrorData::GenericError {
            message: "An Operator manifest has no signing settings ConfigMaps or locked RBAC; \
                      install a stack with release signing from its signed Helm chart"
                .to_string(),
        }));
    }
    if options.format == OperatorOutputFormat::RawManifest && credentials_secret_name.is_none() {
        validate_runtime_encryption_key(options.encryption_key)?;
    }
    validate_operator_options(&options)?;
    validate_product_operator_options(
        credentials_secret_name,
        credentials_encryption_key_sha256,
        resource_name,
    )?;
    let operator_image_report = image_identity
        .map(|identity| build_operator_image_report(options.image, identity))
        .transpose()?;

    let stack_settings_json = options
        .stack_settings
        .filter(|settings| **settings != StackSettings::default())
        .map(to_stable_json)
        .transpose()
        .context(ErrorData::JsonSerializationFailed {
            reason: "failed to serialize operator stack settings".to_string(),
        })?;

    let base_name = sanitize_chart_name(options.project_name);
    let operator_name = resource_name
        .map(str::to_string)
        .unwrap_or_else(|| format!("{base_name}-operator"));
    let identity_pvc_name = format!("{operator_name}-identity");
    let integrated_product_chart = log_collector_name.is_some();
    let log_collector_name = log_collector_name
        .map(str::to_string)
        .unwrap_or_else(|| format!("{operator_name}-whitelabeled-log-collector"));
    // Product charts pin an Operator image built with the readiness server.
    // The standalone generator accepts arbitrary released images, including
    // versions that predate that endpoint, so it must not require the probe.
    let supports_readiness = credentials_secret_name.is_some();
    let creates_credentials_secret = credentials_secret_name.is_none();
    let credentials_secret_name = credentials_secret_name.unwrap_or(operator_name.as_str());

    // The install namespace: where every operator object lives, the binding
    // subject's namespace, and (in `Namespace` scope) the observed namespace. A
    // Helm template defers it to `.Release.Namespace`; a raw manifest pins it to
    // a concrete value so `kubectl apply` and binding subjects resolve.
    let namespace_expr = match options.format {
        OperatorOutputFormat::HelmTemplate => "{{ .Release.Namespace }}".to_string(),
        OperatorOutputFormat::RawManifest => options
            .install_namespace
            .expect("validated by validate_operator_options")
            .to_string(),
    };
    let namespace = namespace_expr.as_str();

    // OPERATOR_NAME is the per-environment identity. A raw manifest carries the
    // concrete name; a Helm template sources it per install from values so one
    // file registers every customer environment distinctly.
    let environment_name_expr = match options.format {
        OperatorOutputFormat::HelmTemplate => "{{ .Release.Name }}".to_string(),
        OperatorOutputFormat::RawManifest => options
            .environment_name
            .expect("validated by validate_operator_options")
            .to_string(),
    };

    let label_instance = resource_name.unwrap_or(base_name.as_str());
    let labels = operator_labels(label_instance, options.format);
    let cluster_wide = options.scope.is_cluster_wide();

    // White-labeled access-request CRD names, derived from the branded domain.
    // The operator carries the same domain at runtime, so both agree on the CRD.
    let crd_names = alien_core::access_request_crd::access_request_crd_names(options.label_domain);

    let mut docs = Vec::new();
    // The access-request CRD is cluster-scoped and must exist before any CR is
    // created. Register it up front, regardless of namespace/cluster scope.
    docs.push(access_request_crd_doc(&crd_names));
    docs.push(operator_service_account_doc(
        namespace,
        &operator_name,
        &labels,
        options.format,
    ));
    // Cluster-wide (label) scope needs cluster-scoped read RBAC; namespace scope
    // stays a namespaced Role. Both grant read-only + the access-request CRD.
    if cluster_wide {
        docs.push(operator_clusterrole_doc(
            &operator_name,
            &labels,
            &crd_names,
            options.permission,
            options.custom_operation_permissions,
            options.format,
        ));
        docs.push(operator_clusterrolebinding_doc(
            namespace,
            &operator_name,
            &labels,
        ));
    } else {
        docs.push(operator_role_doc(
            namespace,
            &operator_name,
            &labels,
            &crd_names,
            options.permission,
            options.custom_operation_permissions,
            options.format,
        ));
        docs.push(operator_rolebinding_doc(namespace, &operator_name, &labels));
    }
    // The workload `patch` grant and the policy that limits it to a restart are
    // one decision: both come from `restart_grants`.
    let (policy_docs, restart_hook_docs) = workload_restart_policy_docs(
        &operator_name,
        namespace,
        options.scope,
        &labels,
        &restart_grants(
            options.permission,
            options.custom_operation_permissions,
            options.format,
        ),
        dynamic_containers,
        options.image,
        if integrated_product_chart {
            ".Values.remoteOperator"
        } else {
            ".Values.runtime"
        },
    );
    docs.extend(policy_docs);
    // Dynamic workloads need write access in this deployment namespace only.
    // Keep it in a Role even when inventory observation uses a ClusterRole.
    if dynamic_containers {
        docs.push(dynamic_container_role_doc(
            namespace,
            &operator_name,
            &labels,
        ));
        docs.push(dynamic_container_rolebinding_doc(
            namespace,
            &operator_name,
            &labels,
        ));
    }
    if creates_credentials_secret {
        docs.push(operator_secret_doc(
            namespace,
            &operator_name,
            options.group_token,
            options.encryption_key,
            options
                .log_collector
                .as_ref()
                .map(|collector| collector.token),
            &labels,
        ));
    }
    docs.push(operator_identity_pvc_doc(
        namespace,
        &identity_pvc_name,
        &labels,
        resource_name.is_some(),
    ));
    docs.push(operator_deployment_doc(
        namespace,
        &operator_name,
        &identity_pvc_name,
        credentials_secret_name,
        supports_readiness,
        identity_initialized_config_map,
        &options,
        namespace,
        &environment_name_expr,
        options.label_selector,
        &labels,
        stack_settings_json.as_deref(),
        operator_image_report.as_ref(),
        &log_collector_name,
        integrated_product_chart,
        dynamic_containers,
    ));
    if let Some(log_collector) = options
        .log_collector
        .as_ref()
        .filter(|_| integrated_product_chart)
    {
        // Product charts manage workloads under the chart's runtime scope, not
        // under the separately named Remote Operator Deployment.
        let default_collector_scope = if identity_initialized_config_map.is_some()
            && options.format == OperatorOutputFormat::HelmTemplate
        {
            (
                "{{ .Values.logCollector.scope.deploymentLabelKey }}".to_string(),
                "{{ include \"deployment.serviceAccountPrefix\" . | regexQuoteMeta }}".to_string(),
            )
        } else {
            (
                branded_tag_key(
                    alien_core::access_request_crd::current_kubernetes_label_domain(
                        options
                            .label_domain
                            .unwrap_or(alien_core::DEFAULT_ALIEN_LABEL_DOMAIN),
                    ),
                    ALIEN_STACK_TAG_KEY,
                ),
                operator_name.clone(),
            )
        };
        let mut collector_labels = labels.clone();
        collector_labels.insert(
            "app.kubernetes.io/name".to_string(),
            "log-collector".to_string(),
        );
        collector_labels.insert(
            "app.kubernetes.io/component".to_string(),
            "whitelabeled-log-collector".to_string(),
        );
        collector_labels.insert(
            "alien.dev/log-collector-exclude".to_string(),
            "true".to_string(),
        );
        let mut node_docs = Vec::new();
        node_docs.push(operator_service_doc(namespace, &operator_name, &labels));
        node_docs.push(operator_log_collector_service_account_doc(
            namespace,
            &log_collector_name,
            &collector_labels,
        ));
        node_docs.push(operator_log_collector_role_doc(
            namespace,
            &log_collector_name,
            &collector_labels,
        ));
        node_docs.push(operator_log_collector_role_binding_doc(
            namespace,
            &log_collector_name,
            &collector_labels,
        ));
        node_docs.push(operator_log_collector_configmap_doc(
            namespace,
            &operator_name,
            &log_collector_name,
            namespace,
            &collector_labels,
            log_collector,
            (&default_collector_scope.0, &default_collector_scope.1),
            options.format == OperatorOutputFormat::HelmTemplate,
        ));
        node_docs.push(operator_log_collector_daemonset_doc(
            namespace,
            &log_collector_name,
            credentials_secret_name,
            log_collector.image,
            &collector_labels,
            options.format,
        ));
        for doc in node_docs {
            docs.push(format!("{{{{- if and .Values.logCollector.enabled (eq (default \"nodeAgent\" .Values.logCollector.mode) \"nodeAgent\") }}}}\n{doc}{{{{- end }}}}\n"));
        }
    }
    if options.log_collector.is_some() {
        docs.push(operator_pod_log_role_doc(
            namespace,
            &operator_name,
            &labels,
            options.format,
        ));
        docs.push(operator_pod_log_role_binding_doc(
            namespace,
            &operator_name,
            &labels,
            options.format,
        ));
    }

    docs.extend(restart_hook_docs);
    Ok(ensure_trailing_newline(docs.join("---\n")))
}

/// Render one complete values file from registered deployment state.
pub fn render_manager_fetch_values(options: ManagerFetchHelmValuesOptions<'_>) -> Result<String> {
    if !options.runtime_encryption_key.is_empty() {
        validate_runtime_encryption_key(options.runtime_encryption_key)?;
    }

    // These values name no infrastructure, so no emitter runs.
    let analysis = ChartAnalysis::from_stack(options.stack, None)?;
    let mut yaml = String::new();

    yaml.push_str("management:\n");
    match options.credential {
        ManagementCredential::Token(token) => {
            yaml.push_str(&format!("  token: {}\n", yaml_string(token)));
        }
        ManagementCredential::EnrollmentCode { code, audience } => {
            yaml.push_str("  token: ''\n");
            yaml.push_str(&format!("  enrollmentCode: {}\n", yaml_string(code)));
            yaml.push_str(&format!("  audience: {}\n", yaml_string(audience)));
        }
    }
    yaml.push_str(&format!(
        "  name: {}\n",
        yaml_string(options.deployment_name)
    ));
    yaml.push_str(&format!("  url: {}\n", yaml_string(options.manager_url)));
    yaml.push_str(&format!(
        "  deploymentId: {}\n",
        yaml_string(options.deployment_id)
    ));
    yaml.push_str(&format!(
        "  updates: {}\n",
        yaml_string(updates_mode_value(options.stack_settings.updates))
    ));
    yaml.push_str(&format!(
        "  telemetry: {}\n",
        yaml_string(telemetry_mode_value(options.stack_settings.telemetry))
    ));
    yaml.push_str(&format!(
        "  healthChecks: {}\n\n",
        yaml_string(heartbeats_mode_value(options.stack_settings.heartbeats))
    ));

    yaml.push_str("runtime:\n");
    yaml.push_str("  encryption:\n");
    yaml.push_str(&format!(
        "    key: {}\n\n",
        yaml_string(options.runtime_encryption_key)
    ));

    append_stack_settings(&mut yaml, options.stack_settings)?;
    yaml.push('\n');
    append_registered_infrastructure(
        &mut yaml,
        options.stack,
        options.stack_state,
        options.base_platform,
    );
    yaml.push_str("infrastructureExistingSecret: \"\"\n\n");

    match options.base_platform {
        Some(platform) => yaml.push_str(&format!(
            "basePlatform: {}\n",
            yaml_string(platform.as_str())
        )),
        None => yaml.push_str("basePlatform: null\n"),
    }
    yaml.push_str("basePlatformConfig:\n");
    yaml.push_str("  gcp:\n");
    yaml.push_str(&format!(
        "    projectId: {}\n",
        yaml_string(options.gcp_project_id.unwrap_or(""))
    ));
    yaml.push_str(&format!(
        "    region: {}\n",
        yaml_string(options.region.unwrap_or(""))
    ));
    yaml.push_str("  aws:\n");
    yaml.push_str(&format!(
        "    region: {}\n",
        yaml_string(options.region.unwrap_or(""))
    ));
    yaml.push_str("  azure:\n");
    yaml.push_str(&format!(
        "    location: {}\n",
        yaml_string(options.azure_location.or(options.region).unwrap_or(""))
    ));
    if let Some(azure_config) =
        azure_base_platform_config(options.stack_state, options.base_platform)?
    {
        yaml.push_str(&format!(
            "    subscriptionId: {}\n",
            yaml_string(&azure_config.subscription_id)
        ));
        if let Some(tenant_id) = azure_config.tenant_id {
            yaml.push_str(&format!("    tenantId: {}\n", yaml_string(&tenant_id)));
        }
    }
    yaml.push_str(&format!(
        "serviceAccountPrefix: {}\n",
        yaml_string(&options.stack_state.resource_prefix)
    ));
    yaml.push_str("logCollector:\n");
    yaml.push_str("  scope:\n");
    yaml.push_str(&format!(
        "    deploymentLabelValue: {}\n",
        yaml_string(&options.stack_state.resource_prefix)
    ));
    yaml.push('\n');

    append_manager_service_account(&mut yaml, options.stack_state, options.base_platform)?;
    append_registered_service_accounts(
        &mut yaml,
        &analysis,
        options.stack_state,
        options.base_platform,
    );
    append_runtime_cloud_identity(&mut yaml, options.base_platform);
    append_cluster_bootstrap(
        &mut yaml,
        options.stack,
        options.stack_state,
        options.base_platform,
    );
    append_services(&mut yaml, &analysis);
    yaml.push_str("\npublicEndpoints: {}\n");

    Ok(yaml)
}

fn validate_runtime_encryption_key(key: &str) -> Result<()> {
    if key.len() == 64 && key.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(());
    }

    Err(AlienError::new(ErrorData::GenericError {
        message: "runtime encryption key must be exactly 64 hex characters".to_string(),
    }))
}

fn build_operator_image_report(
    image: &str,
    identity: OperatorImageIdentityOptions<'_>,
) -> Result<OperatorImageReport> {
    let digest = image
        .rsplit_once('@')
        .map(|(_, digest)| digest.to_string())
        .ok_or_else(|| {
            AlienError::new(ErrorData::GenericError {
                message: "operator image identity requires repository@sha256:digest form"
                    .to_string(),
            })
        })?;
    let (source, package_id, package_version) = match identity {
        OperatorImageIdentityOptions::Configured => (OperatorImageSource::Configured, None, None),
        OperatorImageIdentityOptions::Package {
            package_id,
            package_version,
        } => (
            OperatorImageSource::Package,
            Some(package_id.to_string()),
            Some(package_version.to_string()),
        ),
    };
    let report = OperatorImageReport {
        source,
        package_id,
        package_version,
        image: image.to_string(),
        digest,
    };
    report.validate().map_err(|message| {
        AlienError::new(ErrorData::GenericError {
            message: message.to_string(),
        })
    })?;
    Ok(report)
}

fn validate_operator_options(options: &OperatorManifestOptions<'_>) -> Result<()> {
    for operation in options.custom_operation_permissions {
        operation.validate().context(ErrorData::GenericError {
            message: format!(
                "invalid Kubernetes permissions for {}/{}",
                operation.plugin, operation.operation
            ),
        })?;
    }
    let invalid = |message: &str| {
        Err(AlienError::new(ErrorData::GenericError {
            message: message.to_string(),
        }))
    };

    // A label selector, when given, must be non-empty.
    if let Some(selector) = options.label_selector {
        if selector.trim().is_empty() {
            return invalid("operator label selector must not be empty");
        }
    }

    if let Some(collector) = &options.log_collector {
        match (collector.pod_label_key, collector.pod_label_value) {
            (None, None) => {}
            (Some(key), Some(value))
                if valid_kubernetes_pod_label_key(key) && valid_kubernetes_label_name(value) => {}
            _ => {
                return invalid(
                    "log collector Pod label key and value must be set together and be valid Kubernetes labels",
                );
            }
        }
    }

    // Raw manifests are applied to one concrete cluster, so the install namespace
    // and per-environment identity must be concrete. Helm defers both to install.
    if options.format == OperatorOutputFormat::RawManifest {
        if options
            .install_namespace
            .map(|ns| ns.trim().is_empty())
            .unwrap_or(true)
        {
            return invalid("raw manifests require an install namespace");
        }
        if options
            .environment_name
            .map(|name| name.trim().is_empty())
            .unwrap_or(true)
        {
            return invalid("raw manifests require an environment name");
        }
    }

    Ok(())
}

fn valid_kubernetes_label_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
}

fn valid_kubernetes_pod_label_key(value: &str) -> bool {
    match value.split_once('/') {
        Some((domain, name)) => {
            alien_core::access_request_crd::is_valid_kubernetes_label_domain(domain)
                && valid_kubernetes_label_name(name)
        }
        None => valid_kubernetes_label_name(value),
    }
}

fn validate_product_operator_options(
    credentials_secret_name: Option<&str>,
    credentials_encryption_key_sha256: Option<&str>,
    resource_name: Option<&str>,
) -> Result<()> {
    let invalid = |message: &str| {
        Err(AlienError::new(ErrorData::GenericError {
            message: message.to_string(),
        }))
    };
    if credentials_secret_name.is_some_and(|name| name.trim().is_empty()) {
        return invalid("operator credentials Secret name must not be empty");
    }
    if credentials_encryption_key_sha256.is_some_and(|fingerprint| fingerprint.trim().is_empty()) {
        return invalid("operator credentials encryption-key SHA-256 must not be empty");
    }
    if credentials_secret_name.is_some() != credentials_encryption_key_sha256.is_some() {
        return invalid(
            "operator product credentials require both a Secret name and encryption-key SHA-256",
        );
    }
    if resource_name.is_some_and(|name| name.trim().is_empty()) {
        return invalid("operator resource name must not be empty");
    }
    Ok(())
}

fn operator_labels(instance_name: &str, format: OperatorOutputFormat) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("app.kubernetes.io/name".to_string(), "operator".to_string()),
        (
            "app.kubernetes.io/instance".to_string(),
            instance_name.to_string(),
        ),
        (
            "app.kubernetes.io/component".to_string(),
            "operator".to_string(),
        ),
        (
            "app.kubernetes.io/managed-by".to_string(),
            match format {
                OperatorOutputFormat::RawManifest => "kubectl",
                OperatorOutputFormat::HelmTemplate => "{{ .Release.Service }}",
            }
            .to_string(),
        ),
    ])
}

fn operator_service_account_doc(
    namespace: &str,
    operator_name: &str,
    labels: &BTreeMap<String, String>,
    format: OperatorOutputFormat,
) -> String {
    let mut yaml = operator_metadata_doc("v1", "ServiceAccount", namespace, operator_name, labels);
    if format == OperatorOutputFormat::HelmTemplate {
        yaml.push_str("  {{- with .Values.remoteOperator.serviceAccountAnnotations }}\n");
        yaml.push_str("  annotations:\n");
        yaml.push_str("    {{- toYaml . | nindent 4 }}\n");
        yaml.push_str("  {{- end }}\n");
    }
    yaml.push_str("automountServiceAccountToken: true\n");
    yaml
}

fn operator_role_doc(
    namespace: &str,
    operator_name: &str,
    labels: &BTreeMap<String, String>,
    crd_names: &AccessRequestCrdNames,
    permission: OperatorPermission,
    custom_operations: &[KubernetesOperationPermissions],
    format: OperatorOutputFormat,
) -> String {
    let mut yaml = operator_metadata_doc(
        "rbac.authorization.k8s.io/v1",
        "Role",
        namespace,
        operator_name,
        labels,
    );
    yaml.push_str(&operator_rules(crd_names, permission, custom_operations));
    yaml
}

fn operator_rolebinding_doc(
    namespace: &str,
    operator_name: &str,
    labels: &BTreeMap<String, String>,
) -> String {
    let mut yaml = operator_metadata_doc(
        "rbac.authorization.k8s.io/v1",
        "RoleBinding",
        namespace,
        operator_name,
        labels,
    );
    yaml.push_str(&format!(
        r#"subjects:
  - kind: ServiceAccount
    name: {}
    namespace: {}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: {}
"#,
        yaml_string(operator_name),
        yaml_string(namespace),
        yaml_string(operator_name)
    ));
    yaml
}

fn dynamic_container_role_doc(
    namespace: &str,
    operator_name: &str,
    labels: &BTreeMap<String, String>,
) -> String {
    let role_name = dynamic_container_role_name(operator_name);
    let mut yaml = operator_metadata_doc(
        "rbac.authorization.k8s.io/v1",
        "Role",
        namespace,
        &role_name,
        labels,
    );
    yaml.push_str(&operator_feature_rules(OperatorFeature::DynamicContainers));
    yaml
}

/// The `rules:` block of the Role a runtime feature needs, from the same list
/// the permission review shows.
fn operator_feature_rules(feature: OperatorFeature) -> String {
    let mut yaml = String::from("rules:\n");
    for rule in alien_permissions::operations::kubernetes::operator_runtime_rules()
        .into_iter()
        .filter(|rule| rule.feature == Some(feature))
    {
        yaml.push_str(&format!(
            "  - apiGroups: [{}]\n    resources: [{}]\n    verbs: [{}]\n",
            yaml_string(&rule.api_group),
            yaml_string(&rule.resource),
            rule.verbs
                .iter()
                .map(|verb| yaml_string(verb))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    yaml
}

fn dynamic_container_rolebinding_doc(
    namespace: &str,
    operator_name: &str,
    labels: &BTreeMap<String, String>,
) -> String {
    let role_name = dynamic_container_role_name(operator_name);
    let mut yaml = operator_metadata_doc(
        "rbac.authorization.k8s.io/v1",
        "RoleBinding",
        namespace,
        &role_name,
        labels,
    );
    yaml.push_str(&format!(
        r#"subjects:
  - kind: ServiceAccount
    name: {}
    namespace: {}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: {}
"#,
        yaml_string(operator_name),
        yaml_string(namespace),
        yaml_string(&role_name),
    ));
    yaml
}

fn dynamic_container_role_name(operator_name: &str) -> String {
    if operator_name.contains("{{") {
        // Product charts resolve the Operator name at Helm render time. Hash
        // the rendered release identity, not the literal template expression.
        return "{{ printf \"alien-dc-%s\" (include \"deployment.remoteOperatorResourceName\" . | sha256sum | trunc 24) }}".to_string();
    }
    let digest = Sha256::digest(operator_name.as_bytes());
    let hex = format!("{digest:x}");
    format!("alien-dc-{}", &hex[..24])
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct OperatorRuleScope {
    api_group: String,
    resource: String,
    resource_names: BTreeSet<String>,
}

#[derive(Default)]
struct OperatorRuleGrant {
    verbs: BTreeSet<String>,
    reasons: BTreeSet<String>,
}

/// Kubernetes operation rules shared by the namespaced `Role` and cluster-wide
/// `ClusterRole`.
///
/// The Operator's own runtime rules come from
/// [`alien_permissions::operations::kubernetes::operator_runtime_rules`], the
/// same list the permission review shows. Every other workload rule comes from
/// an enabled operation's declared requirements, filtered by the permission
/// ceiling: `Diagnostics` keeps read verbs only.
///
/// Plus the access-request custom resource, which the operator creates
/// (materializing a control-plane access request the customer must authorize)
/// and updates the `status` of (recording the approval window read back from
/// the customer). The operator never executes commands from the CR — the
/// customer's approval is reported back to the control plane, which dispatches
/// the commands through the normal commands queue.
///
/// The access-request `apiGroups`/`resources` are white-labeled from `names` so
/// a vendor build grants access to *their* CRD, matching the CRD doc below.
fn operator_rules(
    names: &AccessRequestCrdNames,
    permission: OperatorPermission,
    custom_operations: &[KubernetesOperationPermissions],
) -> String {
    // Normalize runtime and operation grants together. Names are part of the key:
    // sharing a grant never widens a named requirement to all resources.
    let mut rules = BTreeMap::<OperatorRuleScope, OperatorRuleGrant>::new();
    let mut add_rule = |group: &str, resource: &str, resource_names, verbs, reason| {
        let grant = rules
            .entry(OperatorRuleScope {
                api_group: group.to_owned(),
                resource: resource.to_owned(),
                resource_names,
            })
            .or_default();
        grant.verbs.extend(verbs);
        grant.reasons.insert(reason);
    };
    let status_resource = format!("{}/status", names.plural);
    for rule in alien_permissions::operations::kubernetes::operator_runtime_rules()
        .into_iter()
        .filter(|rule| rule.feature.is_none())
    {
        add_rule(
            &rule.api_group,
            &rule.resource,
            BTreeSet::new(),
            rule.verbs.into_iter().collect(),
            format!("the Operator runtime: {}.", rule.reason),
        );
    }
    let access_requests: [(&str, &[&str], &str); 2] = [
        (
            &names.plural,
            &["get", "list", "watch", "create", "update", "patch"],
            "access-request materialization and approval observation.",
        ),
        (
            &status_resource,
            &["get", "update", "patch"],
            "access-request status reporting.",
        ),
    ];
    for (resource, verbs, reason) in access_requests {
        add_rule(
            &names.group,
            resource,
            BTreeSet::new(),
            verbs.iter().map(|verb| (*verb).to_owned()).collect(),
            reason.to_owned(),
        );
    }
    for operation in custom_operations {
        for rule in &operation.permissions.rules {
            let verbs: BTreeSet<_> = rule
                .verbs
                .iter()
                .filter(|verb| {
                    // A workload `patch` is rendered only with its policy, below.
                    !workload_restart::is_restart_patch(&rule.api_group, &rule.resource, verb)
                })
                .filter(|verb| {
                    alien_permissions::operations::kubernetes::grants_verb(
                        match permission {
                            OperatorPermission::Diagnostics => {
                                alien_permissions::operations::KubernetesMode::Diagnostics
                            }
                            OperatorPermission::Remediation => {
                                alien_permissions::operations::KubernetesMode::Remediation
                            }
                        },
                        verb,
                    )
                })
                .cloned()
                .collect();
            if !verbs.is_empty() {
                add_rule(
                    &rule.api_group,
                    &rule.resource,
                    rule.resource_names.iter().cloned().collect(),
                    verbs,
                    format!(
                        "{}/{}: {}",
                        operation.plugin, operation.operation, rule.reason
                    ),
                );
            }
        }
    }
    let mut yaml = "rules:\n".to_owned();
    for (scope, grant) in rules {
        for reason in grant.reasons {
            yaml.push_str(&format!("  # Required by {reason}\n"));
        }
        yaml.push_str(&format!(
            "  - apiGroups: [{}]\n    resources: [{}]\n    verbs: [{}]\n",
            yaml_string(&scope.api_group),
            yaml_string(&scope.resource),
            grant
                .verbs
                .iter()
                .map(|verb| yaml_string(verb))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        if !scope.resource_names.is_empty() {
            yaml.push_str(&format!(
                "    resourceNames: [{}]\n",
                scope
                    .resource_names
                    .iter()
                    .map(|name| yaml_string(name))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    yaml
}

/// One workload `patch` rule: a kind and the names it is limited to.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct RestartGrant {
    resource: &'static str,
    resource_names: BTreeSet<String>,
}

/// The workload `patch` rules of the enabled operations, with the reasons that
/// asked for them. This is the single decision behind both the Operator's
/// `patch` rule and the admission policy that limits it to a restart: the Role
/// renders the rules and [`workload_restart_policy_docs`] renders the policies
/// from this value, so neither exists without the other.
///
/// Empty for a read-only (`Diagnostics`) install, and for a raw manifest: a
/// `kubectl apply` cannot tell whether the cluster serves the policy API and
/// would still apply the Role if the policy kind is unknown. A Helm template
/// renders both only where `.Capabilities` says the API is served.
struct RestartGrants(BTreeMap<RestartGrant, BTreeSet<String>>);

fn restart_grants(
    permission: OperatorPermission,
    custom_operations: &[KubernetesOperationPermissions],
    format: OperatorOutputFormat,
) -> RestartGrants {
    let mut grants = BTreeMap::<RestartGrant, BTreeSet<String>>::new();
    if permission != OperatorPermission::Remediation || format != OperatorOutputFormat::HelmTemplate
    {
        return RestartGrants(grants);
    }
    for operation in custom_operations {
        for rule in &operation.permissions.rules {
            if !rule.verbs.iter().any(|verb| {
                workload_restart::is_restart_patch(&rule.api_group, &rule.resource, verb)
            }) {
                continue;
            }
            if let Some(resource) = workload_restart::RESTART_RESOURCES
                .iter()
                .find(|resource| **resource == rule.resource)
            {
                grants
                    .entry(RestartGrant {
                        resource,
                        resource_names: rule.resource_names.iter().cloned().collect(),
                    })
                    .or_default()
                    .insert(format!(
                        "{}/{}: {}",
                        operation.plugin, operation.operation, rule.reason
                    ));
            }
        }
    }
    RestartGrants(grants)
}

/// The objects of the workload `patch` grant: the admission policy, its binding
/// and the Role or ClusterRole carrying the `patch` rule (ordinary release
/// objects), and the binding that gives the Operator that rule, a Helm hook.
///
/// A Role grants nothing until it is bound, so the binding is what must never
/// exist without the policy:
/// - `post-install`, `post-upgrade` and `post-rollback` run only after every
///   release object, the policy included, has been applied. A release that
///   fails earlier creates no new binding.
/// - Helm applies unknown kinds (the policy) after Role and ClusterRole, so
///   inside the release the binding would exist for a moment before the policy.
/// - `before-hook-creation` replaces the binding on each run: the rule is absent
///   for an instant on an upgrade, never present without the policy.
/// - The Role being a release object, a rollback to a chart that has none makes
///   Helm remove it, and the binding left behind grants nothing.
/// - Hook objects are not part of the release, so `helm uninstall` would leave
///   the binding. A `pre-delete` hook of the same kind and name removes it
///   before the policy is deleted: `before-hook-creation` deletes the stored
///   object, the hook recreates it and `hook-succeeded` deletes it again.
///
/// Returns (release objects, hook objects).
fn workload_restart_policy_docs(
    operator_name: &str,
    namespace: &str,
    scope: OperatorScope,
    labels: &BTreeMap<String, String>,
    grants: &RestartGrants,
    dynamic_containers: bool,
    image: &str,
    values_path: &str,
) -> (Vec<String>, Vec<String>) {
    let resources: BTreeSet<&str> = grants.0.keys().map(|grant| grant.resource).collect();
    if resources.is_empty() {
        return (Vec::new(), Vec::new());
    }
    // A template-valued name (`{{ include ... }}`) is used as the expression it
    // wraps; a literal name is quoted.
    let name_expression = match operator_name
        .trim()
        .strip_prefix("{{")
        .and_then(|rest| rest.strip_suffix("}}"))
    {
        Some(expression) => format!("({})", expression.trim()),
        None => helm_string(operator_name),
    };
    // Cluster-scoped objects must not collide across releases.
    let object_name = format!(
        "{{{{ printf \"%s-restart-%s\" {name_expression} (sha256sum (printf \"%s/%s\" .Release.Namespace .Release.Name) | trunc 8) }}}}"
    );
    // The probe account (see `workload_restart::probe`) is named from the
    // policy's name, cut short so the Job's pod label stays valid.
    let probe_name_expression = format!(
        "(printf \"%s-restart-%s-probe\" ({name_expression} | trunc 24) (sha256sum (printf \"%s/%s\" .Release.Namespace .Release.Name) | trunc 8))"
    );
    let probe_name = format!("{{{{ {probe_name_expression} }}}}");
    let mut metadata = String::from("metadata:\n");
    metadata.push_str(&format!("  name: {object_name}\n  labels:\n"));
    append_operator_labels(&mut metadata, labels, 4);
    // The probe patches a Deployment, so the policy always covers Deployments.
    let mut policy_resources = resources.clone();
    policy_resources.insert("deployments");
    let resource_list = policy_resources
        .iter()
        .map(|resource| yaml_string(resource))
        .collect::<Vec<_>>()
        .join(", ");
    let mut policy = format!(
        "apiVersion: admissionregistration.k8s.io/v1\nkind: ValidatingAdmissionPolicy\n{metadata}spec:\n  failurePolicy: Fail\n  matchConstraints:\n    resourceRules:\n      - apiGroups: ['apps']\n        apiVersions: ['v1']\n        operations: ['UPDATE']\n        resources: [{resource_list}]\n  matchConditions:\n    - name: operator-account\n      expression: {{{{ printf \"request.userInfo.username in ['system:serviceaccount:%s:%s', 'system:serviceaccount:%s:%s']\" .Release.Namespace {name_expression} .Release.Namespace {probe_name_expression} | quote }}}}\n"
    );
    if dynamic_containers {
        // A product chart's Operator also creates, updates and deletes the
        // Deployments of its dynamic containers in the release namespace.
        policy.push_str(&format!(
            "    - name: not-a-dynamic-workload\n      expression: {{{{ printf \"{}\" .Release.Namespace | quote }}}}\n",
            workload_restart::dynamic_workload_exemption("'%s'")
        ));
        // With self-update on, the Operator updates its own Deployment (the image of its
        // container). In a product chart it already holds an unrestricted update there, so
        // exempting that one object by name takes nothing from the policy; off, nothing is
        // exempted and the Operator's own Deployment stays under the policy.
        policy.push_str(&format!(
            "{{{{- if and (dig \"selfUpdate\" false .Values.runtime.image) (not (dig \"digest\" \"\" .Values.runtime.image)) }}}}\n    - name: not-the-operator-deployment\n      expression: {{{{ printf \"{}\" .Release.Namespace (include \"deployment.fullname\" .) | quote }}}}\n{{{{- end }}}}\n",
            workload_restart::own_deployment_exemption("'%s'", "'%s'")
        ));
    }
    policy.push_str("  variables:\n");
    for (name, expression) in workload_restart::VARIABLES {
        policy.push_str(&format!(
            "    - name: {name}\n      expression: {}\n",
            helm_string(expression)
        ));
    }
    policy.push_str("  validations:\n");
    for (expression, message) in workload_restart::validations() {
        policy.push_str(&format!(
            "    - expression: {}\n      message: {}\n",
            helm_string(&expression),
            helm_string(message)
        ));
    }
    let mut binding = format!(
        "apiVersion: admissionregistration.k8s.io/v1\nkind: ValidatingAdmissionPolicyBinding\n{metadata}spec:\n  policyName: {object_name}\n  validationActions: ['Deny']\n"
    );
    // A namespaced install's Role covers its own namespace only.
    if !scope.is_cluster_wide() {
        binding.push_str(
            "  matchResources:\n    namespaceSelector:\n      matchLabels:\n        kubernetes.io/metadata.name: {{ .Release.Namespace | quote }}\n",
        );
    }

    // The grant: a Role (namespaced install) or ClusterRole, and its binding.
    let (role_kind, binding_kind) = if scope.is_cluster_wide() {
        ("ClusterRole", "ClusterRoleBinding")
    } else {
        ("Role", "RoleBinding")
    };
    let object_metadata = |kind: &str, annotations: &str| {
        let mut yaml =
            format!("apiVersion: rbac.authorization.k8s.io/v1\nkind: {kind}\n{metadata}");
        if !scope.is_cluster_wide() {
            yaml.push_str(&format!("  namespace: {}\n", yaml_string(namespace)));
        }
        yaml.push_str(annotations);
        yaml
    };
    let mut rules = String::from("rules:\n");
    for (grant, reasons) in &grants.0 {
        for reason in reasons {
            rules.push_str(&format!(
                "  # Required by {reason} (limited to a restart by the admission policy of this chart)\n"
            ));
        }
        if grant.resource_names.is_empty() {
            rules.push_str(&format!(
                "  # No resourceNames: the restart reaches every {} in scope, including ones in kube-system.\n",
                grant.resource
            ));
        }
        rules.push_str(&format!(
            "  - apiGroups: ['apps']\n    resources: [{}]\n    verbs: ['patch']\n",
            yaml_string(grant.resource)
        ));
        if !grant.resource_names.is_empty() {
            rules.push_str(&format!(
                "    resourceNames: [{}]\n",
                grant
                    .resource_names
                    .iter()
                    .map(|name| yaml_string(name))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    let subjects = format!(
        "subjects:\n  - kind: ServiceAccount\n    name: {}\n    namespace: {}\nroleRef:\n  apiGroup: rbac.authorization.k8s.io\n  kind: {role_kind}\n  name: {object_name}\n",
        yaml_string(operator_name),
        yaml_string(namespace)
    );
    let install_hook = "  annotations:\n    helm.sh/hook: post-install,post-upgrade,post-rollback\n    helm.sh/hook-delete-policy: before-hook-creation\n";
    // Also before every install, upgrade and rollback: a binding left behind by an
    // earlier revision that rendered no policy (or whose Role is gone) would grant
    // the patch rule the moment the Role and the policy are applied again, before
    // the policy is enforced. Helm recreates and removes the copy first, so no
    // binding survives into the apply phase; the install copy is created after.
    let delete_hook = "  annotations:\n    helm.sh/hook: pre-install,pre-upgrade,pre-rollback,pre-delete\n    helm.sh/hook-delete-policy: before-hook-creation,hook-succeeded\n";
    // The Role is a release object: alone it grants nothing, and Helm removes
    // it when a rollback goes to a chart that has none. Only the binding, which
    // gives the Operator the rule, is a hook.
    let role = format!("{}{rules}", object_metadata(role_kind, ""));
    let mut hooks = restart_probe_docs(&probe_name, &object_name, namespace, labels, image);
    hooks.extend([
        format!("{}{subjects}", object_metadata(binding_kind, install_hook)),
        format!("{}{subjects}", object_metadata(binding_kind, delete_hook)),
    ]);
    let guard = |doc: String| {
        format!(
            "{{{{- if and ({}) {} }}}}\n{doc}{{{{- end }}}}\n",
            workload_restart::POLICY_API_CONDITION,
            workload_restart::policy_enabled_condition(values_path)
        )
    };
    (
        [policy, binding, role].into_iter().map(guard).collect(),
        hooks.into_iter().map(guard).collect(),
    )
}

/// The hooks that prove the cluster enforces the restart policy before the
/// Operator gets its `patch` permission (see
/// `alien-operator`'s `verify-workload-patch-policy`): a throwaway account that
/// the policy treats like the Operator, allowed to patch one Deployment with
/// zero replicas, and a Job that runs the check as that account. They run
/// before the binding hook (weight 0) and are removed when they succeed or fail
/// (the Job stays after a failure, so its log can be read, and expires on its
/// own).
fn restart_probe_docs(
    probe_name: &str,
    policy_name: &str,
    namespace: &str,
    labels: &BTreeMap<String, String>,
    image: &str,
) -> Vec<String> {
    let metadata_in = |kind: &str, api: &str, weight: i32, delete: &str, in_namespace: &str| {
        let mut yaml = format!("apiVersion: {api}\nkind: {kind}\nmetadata:\n  name: {probe_name}\n  namespace: {}\n  labels:\n", yaml_string(in_namespace));
        append_operator_labels(&mut yaml, labels, 4);
        yaml.push_str(&format!(
            "  annotations:\n    helm.sh/hook: post-install,post-upgrade,post-rollback\n    helm.sh/hook-weight: \"{weight}\"\n    helm.sh/hook-delete-policy: {delete}\n"
        ));
        yaml
    };
    let metadata = |kind: &str, api: &str, weight: i32, delete: &str| {
        metadata_in(kind, api, weight, delete, namespace)
    };
    let all = "before-hook-creation,hook-succeeded,hook-failed";
    let account = metadata("ServiceAccount", "v1", -40, all);
    let role = format!(
        "{}rules:\n  - apiGroups: ['apps']\n    resources: ['deployments']\n    resourceNames: [\"{probe_name}\"]\n    verbs: ['patch']\n",
        metadata("Role", "rbac.authorization.k8s.io/v1", -40, all)
    );
    let binding = format!(
        "{}subjects:\n  - kind: ServiceAccount\n    name: \"{probe_name}\"\n    namespace: {}\nroleRef:\n  apiGroup: rbac.authorization.k8s.io\n  kind: Role\n  name: \"{probe_name}\"\n",
        metadata("RoleBinding", "rbac.authorization.k8s.io/v1", -40, all),
        yaml_string(namespace)
    );
    // The check counts the API servers from the addresses of the `kubernetes`
    // Service's EndpointSlice in `default`: the probe account may read that one
    // object, nothing else there. `default` always exists and is not a managed
    // namespace; where even this is refused, the check cannot count and uses a
    // fixed sample instead (the grant is a hook, so it is applied before the
    // check; a refusal there fails the release like any hook).
    // Named apart from the probe's own Role, which is in the release namespace
    // (`default` can be that namespace).
    let count_name = format!("{probe_name}-count");
    let named = |yaml: String| {
        yaml.replacen(
            &format!("name: {probe_name}\n"),
            &format!("name: {count_name}\n"),
            1,
        )
    };
    let count_role = format!(
        "{}rules:\n  - apiGroups: ['discovery.k8s.io']\n    resources: ['endpointslices']\n    resourceNames: ['kubernetes']\n    verbs: ['get']\n",
        named(metadata_in("Role", "rbac.authorization.k8s.io/v1", -40, all, "default"))
    );
    let count_binding = format!(
        "{}subjects:\n  - kind: ServiceAccount\n    name: \"{probe_name}\"\n    namespace: {}\nroleRef:\n  apiGroup: rbac.authorization.k8s.io\n  kind: Role\n  name: \"{count_name}\"\n",
        named(metadata_in("RoleBinding", "rbac.authorization.k8s.io/v1", -40, all, "default")),
        yaml_string(namespace)
    );
    let pod_settings = "runAsNonRoot: true\n        runAsUser: 1000\n        runAsGroup: 1000\n        seccompProfile:\n          type: RuntimeDefault\n";
    let container_settings = "allowPrivilegeEscalation: false\n            readOnlyRootFilesystem: true\n            capabilities:\n              drop: [\"ALL\"]\n";
    let selector =
        format!("selector:\n    matchLabels:\n      alien.dev/restart-probe: \"{probe_name}\"\n");
    let deployment = format!(
        "{}spec:\n  replicas: 0\n  {selector}  template:\n    metadata:\n      labels:\n        alien.dev/restart-probe: \"{probe_name}\"\n    spec:\n      automountServiceAccountToken: false\n      {{{{- with (($.Values.runtime | default dict).imagePullSecrets) }}}}\n      imagePullSecrets:\n        {{{{- toYaml . | nindent 8 }}}}\n      {{{{- end }}}}\n      securityContext:\n        {pod_settings}      containers:\n        - name: probe\n          image: {}\n          imagePullPolicy: IfNotPresent\n          securityContext:\n            {container_settings}",
        metadata("Deployment", "apps/v1", -30, all),
        yaml_string(image)
    );
    // The Job stays after a failure: its log says why.
    let job = format!(
        "{}spec:\n  backoffLimit: 0\n  activeDeadlineSeconds: 180\n  ttlSecondsAfterFinished: 3600\n  template:\n    spec:\n      restartPolicy: Never\n      serviceAccountName: \"{probe_name}\"\n      {{{{- with (($.Values.runtime | default dict).imagePullSecrets) }}}}\n      imagePullSecrets:\n        {{{{- toYaml . | nindent 8 }}}}\n      {{{{- end }}}}\n      securityContext:\n        {pod_settings}      containers:\n        - name: verify\n          image: {}\n          imagePullPolicy: IfNotPresent\n          args:\n            - verify-workload-patch-policy\n            - {}\n            - \"--deployment={probe_name}\"\n            - \"--policy={policy_name}\"\n          resources:\n            requests:\n              cpu: 10m\n              memory: 32Mi\n            limits:\n              memory: 128Mi\n          securityContext:\n            {container_settings}",
        metadata("Job", "batch/v1", -20, "before-hook-creation,hook-succeeded"),
        yaml_string(image),
        yaml_string(&format!("--namespace={namespace}"))
    );
    vec![
        account,
        role,
        binding,
        count_role,
        count_binding,
        deployment,
        job,
    ]
}

/// The access-request `CustomResourceDefinition`, white-labeled from `names`.
///
/// One CR is a **time-boxed grant**: a control-plane access request (usually a
/// remediation plan) proposing a set of commands the customer must authorize.
/// The customer reviews the commands and approves by patching a duration —
/// `kubectl patch … --type=merge -p '{"spec":{"approvedForMinutes":360}}'` — to
/// authorize the grant for that many minutes. The operator records the resulting
/// window in `status.approvedUntil` and reports the approval back to the control
/// plane, which then dispatches the commands one by one through the normal
/// commands queue. The operator does **not** execute commands from the CR.
///
/// Printer columns show STATE/COMMANDS/APPROVED-UNTIL/AGE.
///
/// Appended to the operator manifest so `kubectl apply`/Helm registers the kind
/// before any CR is created.
pub(crate) fn access_request_crd_doc(names: &AccessRequestCrdNames) -> String {
    format!(
        r#"apiVersion: apiextensions.k8s.io/v1
kind: CustomResourceDefinition
metadata:
  name: {crd_name}
spec:
  group: {group}
  scope: Namespaced
  names:
    plural: {plural}
    singular: {singular}
    kind: {kind}
    shortNames: ["{short_name}"]
  versions:
    - name: {version}
      served: true
      storage: true
      subresources:
        status: {{}}
      additionalPrinterColumns:
        - name: State
          type: string
          jsonPath: .status.state
        - name: Commands
          type: integer
          jsonPath: .status.commandCount
        - name: Approved-Until
          type: date
          jsonPath: .status.approvedUntil
        - name: Age
          type: date
          jsonPath: .metadata.creationTimestamp
      schema:
        openAPIV3Schema:
          type: object
          properties:
            spec:
              type: object
              required: ["requestId", "commands"]
              properties:
                requestId:
                  type: string
                  description: Control-plane access-request id this CR mirrors.
                title:
                  type: string
                  description: Human-readable title (e.g. the remediation plan title).
                reason:
                  type: string
                  description: Why access is being requested.
                commands:
                  type: array
                  description: The commands this grant covers.
                  items:
                    type: object
                    required: ["command"]
                    properties:
                      command:
                        type: string
                        description: Command name, <plugin>/<operation>.
                      summary:
                        type: string
                        description: One-line human summary for display.
                      params:
                        type: object
                        x-kubernetes-preserve-unknown-fields: true
                        description: Exact operation parameters covered by the grant.
                approvedForMinutes:
                  type: integer
                  minimum: 1
                  description: >-
                    Set by the customer to approve the grant for this many
                    minutes. The operator computes status.approvedUntil from it.
            status:
              type: object
              properties:
                state:
                  type: string
                  description: PENDING_APPROVAL | APPROVED | EXPIRED | REVOKED
                commandCount:
                  type: integer
                  description: Number of commands this grant covers.
                approvedAt:
                  type: string
                  description: When the customer approved (RFC3339).
                approvedUntil:
                  type: string
                  description: >-
                    Instant the grant is authorized until (RFC3339), computed as
                    approvedAt + approvedForMinutes. After this the control plane
                    must not dispatch the grant's commands.
"#,
        crd_name = names.crd_name,
        group = names.group,
        plural = names.plural,
        singular = names.singular,
        kind = names.kind,
        short_name = names.short_name,
        version = alien_core::access_request_crd::ACCESS_REQUEST_CRD_VERSION,
    )
}

/// Cluster-scoped metadata header (no `metadata.namespace`) for `ClusterRole` and
/// `ClusterRoleBinding`, which are not namespaced objects.
fn operator_cluster_metadata_doc(
    kind: &str,
    name: &str,
    labels: &BTreeMap<String, String>,
) -> String {
    let mut yaml = String::new();
    yaml.push_str("apiVersion: rbac.authorization.k8s.io/v1\n");
    yaml.push_str(&format!("kind: {}\n", yaml_string(kind)));
    yaml.push_str("metadata:\n");
    yaml.push_str(&format!("  name: {}\n", yaml_string(name)));
    yaml.push_str("  labels:\n");
    append_operator_labels(&mut yaml, labels, 4);
    yaml
}

fn operator_clusterrole_doc(
    operator_name: &str,
    labels: &BTreeMap<String, String>,
    crd_names: &AccessRequestCrdNames,
    permission: OperatorPermission,
    custom_operations: &[KubernetesOperationPermissions],
    format: OperatorOutputFormat,
) -> String {
    let mut yaml = operator_cluster_metadata_doc("ClusterRole", operator_name, labels);
    yaml.push_str(&operator_rules(crd_names, permission, custom_operations));
    yaml
}

fn operator_clusterrolebinding_doc(
    subject_namespace: &str,
    operator_name: &str,
    labels: &BTreeMap<String, String>,
) -> String {
    let mut yaml = operator_cluster_metadata_doc("ClusterRoleBinding", operator_name, labels);
    yaml.push_str(&format!(
        r#"subjects:
  - kind: ServiceAccount
    name: {}
    namespace: {}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: {}
"#,
        yaml_string(operator_name),
        yaml_string(subject_namespace),
        yaml_string(operator_name)
    ));
    yaml
}

fn operator_secret_doc(
    namespace: &str,
    operator_name: &str,
    group_token: &str,
    encryption_key: &str,
    collector_token: Option<&str>,
    labels: &BTreeMap<String, String>,
) -> String {
    let mut yaml = operator_metadata_doc("v1", "Secret", namespace, operator_name, labels);
    yaml.push_str("type: Opaque\n");
    yaml.push_str("stringData:\n");
    yaml.push_str(&format!("  sync-token: {}\n", yaml_string(group_token)));
    yaml.push_str(&format!(
        "  encryption-key: {}\n",
        yaml_string(encryption_key)
    ));
    if let Some(collector_token) = collector_token {
        yaml.push_str(&format!(
            "  collector-token: {}\n",
            yaml_string(collector_token)
        ));
    }
    yaml
}

fn operator_identity_pvc_doc(
    namespace: &str,
    pvc_name: &str,
    labels: &BTreeMap<String, String>,
    retain_on_helm_uninstall: bool,
) -> String {
    let mut yaml =
        operator_metadata_doc("v1", "PersistentVolumeClaim", namespace, pvc_name, labels);
    if retain_on_helm_uninstall {
        yaml.push_str("  annotations:\n");
        yaml.push_str("    helm.sh/resource-policy: keep\n");
    }
    yaml.push_str(
        r#"spec:
  accessModes: ["ReadWriteOnce"]
  resources:
    requests:
      storage: "1Gi"
"#,
    );
    yaml
}

/// Pod-log access stays namespaced even when the Operator inventories a whole
/// cluster. Workload operations and log collection have separate permissions.
fn operator_pod_log_role_doc(
    namespace: &str,
    operator_name: &str,
    labels: &BTreeMap<String, String>,
    format: OperatorOutputFormat,
) -> String {
    let name = operator_pod_log_role_name(operator_name, format);
    let mut yaml = String::new();
    if format == OperatorOutputFormat::HelmTemplate {
        yaml.push_str("{{- if and .Values.logCollector.enabled (eq (default \"nodeAgent\" .Values.logCollector.mode) \"podApi\") }}\n");
    }
    yaml.push_str(&operator_metadata_doc(
        "rbac.authorization.k8s.io/v1",
        "Role",
        namespace,
        &name,
        labels,
    ));
    yaml.push_str(&operator_feature_rules(OperatorFeature::PodLogs));
    if format == OperatorOutputFormat::HelmTemplate {
        yaml.push_str("{{- end }}\n");
    }
    yaml
}

fn operator_pod_log_role_binding_doc(
    namespace: &str,
    operator_name: &str,
    labels: &BTreeMap<String, String>,
    format: OperatorOutputFormat,
) -> String {
    let name = operator_pod_log_role_name(operator_name, format);
    let mut yaml = String::new();
    if format == OperatorOutputFormat::HelmTemplate {
        yaml.push_str("{{- if and .Values.logCollector.enabled (eq (default \"nodeAgent\" .Values.logCollector.mode) \"podApi\") }}\n");
    }
    yaml.push_str(&operator_metadata_doc(
        "rbac.authorization.k8s.io/v1",
        "RoleBinding",
        namespace,
        &name,
        labels,
    ));
    yaml.push_str(&format!(
        "roleRef:\n  apiGroup: rbac.authorization.k8s.io\n  kind: Role\n  name: {}\nsubjects:\n  - kind: ServiceAccount\n    name: {}\n    namespace: {}\n",
        yaml_string(&name), yaml_string(operator_name), yaml_string(namespace)
    ));
    if format == OperatorOutputFormat::HelmTemplate {
        yaml.push_str("{{- end }}\n");
    }
    yaml
}

fn operator_pod_log_role_name(operator_name: &str, format: OperatorOutputFormat) -> String {
    if format == OperatorOutputFormat::HelmTemplate {
        format!(
            "{{{{ printf \"%s-%s-pod-logs\" (tpl {} . | trunc 40 | trimSuffix \"-\") (tpl {} . | sha256sum | trunc 8) }}}}",
            helm_string(operator_name),
            helm_string(operator_name)
        )
    } else {
        format!(
            "{}-pod-logs",
            operator_name
                .chars()
                .take(54)
                .collect::<String>()
                .trim_end_matches('-')
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn operator_deployment_doc(
    namespace: &str,
    operator_name: &str,
    identity_pvc_name: &str,
    credentials_secret_name: &str,
    supports_readiness: bool,
    identity_initialized_config_map: Option<&str>,
    options: &OperatorManifestOptions<'_>,
    observed_namespace: &str,
    environment_name: &str,
    label_selector: Option<&str>,
    labels: &BTreeMap<String, String>,
    stack_settings_json: Option<&str>,
    operator_image_report: Option<&OperatorImageReport>,
    log_collector_name: &str,
    integrated_product_chart: bool,
    dynamic_containers: bool,
) -> String {
    let mut yaml = operator_metadata_doc("apps/v1", "Deployment", namespace, operator_name, labels);
    yaml.push_str("spec:\n");
    yaml.push_str("  replicas: 1\n");
    // Only one process can hold the persisted identity lock at a time.
    yaml.push_str("  strategy:\n    type: Recreate\n    rollingUpdate: null\n");
    yaml.push_str("  selector:\n");
    yaml.push_str("    matchLabels:\n");
    append_operator_selector_labels(&mut yaml, labels, 6);
    yaml.push_str("  template:\n");
    yaml.push_str("    metadata:\n");
    yaml.push_str("      labels:\n");
    append_operator_labels(&mut yaml, labels, 8);
    if options.log_collector.is_some() {
        yaml.push_str("        alien.dev/log-collector-exclude: 'true'\n");
    }
    if options.format == OperatorOutputFormat::HelmTemplate {
        yaml.push_str("        {{- with .Values.remoteOperator.podLabels }}\n");
        yaml.push_str("        {{- toYaml . | nindent 8 }}\n");
        yaml.push_str("        {{- end }}\n");
    }
    yaml.push_str("    spec:\n");
    yaml.push_str(&format!(
        "      serviceAccountName: {}\n",
        yaml_string(operator_name)
    ));
    yaml.push_str("      automountServiceAccountToken: true\n");
    yaml.push_str("      securityContext:\n");
    yaml.push_str("        runAsNonRoot: true\n");
    yaml.push_str("        runAsUser: 1000\n");
    yaml.push_str("        runAsGroup: 1000\n");
    yaml.push_str("        fsGroup: 1000\n");
    yaml.push_str("        fsGroupChangePolicy: OnRootMismatch\n");
    yaml.push_str("        seccompProfile:\n");
    yaml.push_str("          type: RuntimeDefault\n");
    yaml.push_str("      containers:\n");
    yaml.push_str("        - name: operator\n");
    yaml.push_str(&format!(
        "          image: {}\n",
        yaml_string(options.image)
    ));
    yaml.push_str("          imagePullPolicy: IfNotPresent\n");
    yaml.push_str("          securityContext:\n");
    yaml.push_str("            allowPrivilegeEscalation: false\n");
    yaml.push_str("            readOnlyRootFilesystem: true\n");
    yaml.push_str("            capabilities:\n");
    yaml.push_str("              drop: [\"ALL\"]\n");
    yaml.push_str("          env:\n");
    append_env_value(&mut yaml, "PLATFORM", "kubernetes");
    append_env_value(&mut yaml, "SYNC_URL", options.manager_url);
    if let Some(report) = operator_image_report {
        append_env_value(
            &mut yaml,
            "ALIEN_OPERATOR_IMAGE_SOURCE",
            match report.source {
                OperatorImageSource::Package => "package",
                OperatorImageSource::Configured => "configured",
            },
        );
        append_env_value(&mut yaml, "ALIEN_OPERATOR_IMAGE_RECEIPT", &report.image);
        append_env_value(&mut yaml, "ALIEN_OPERATOR_IMAGE_DIGEST", &report.digest);
        if let Some(package_id) = report.package_id.as_deref() {
            append_env_value(&mut yaml, "ALIEN_OPERATOR_IMAGE_PACKAGE_ID", package_id);
        }
        if let Some(package_version) = report.package_version.as_deref() {
            append_env_value(
                &mut yaml,
                "ALIEN_OPERATOR_IMAGE_PACKAGE_VERSION",
                package_version,
            );
        }
    }
    append_env_value(&mut yaml, "OPERATOR_NAME", environment_name);
    append_env_value(&mut yaml, "KUBERNETES_NAMESPACE", namespace);
    append_env_value(&mut yaml, "OPERATOR_SCOPE", observed_namespace);
    // Cluster scope observes every namespace; namespace scope stays in its own.
    // The selector (if any) filters within whichever scope is chosen.
    if options.scope.is_cluster_wide() {
        append_env_value(&mut yaml, "OPERATOR_OBSERVE_ALL_NAMESPACES", "true");
    }
    if let Some(label_selector) = label_selector {
        append_env_value(&mut yaml, "OPERATOR_LABEL_SELECTOR", label_selector);
    }
    // The Operator reports the dynamic-container capability only when its
    // chart bound the Role for it.
    if dynamic_containers {
        append_env_value(&mut yaml, "OPERATOR_DYNAMIC_CONTAINERS", "true");
    }
    // Use the host chart's standard appVersion so the pasted template does not
    // require a vendor-specific values key. Raw manifests omit it.
    if options.format == OperatorOutputFormat::HelmTemplate {
        append_env_value(
            &mut yaml,
            "OPERATOR_RELEASE_VERSION",
            "{{ .Chart.AppVersion }}",
        );
    }
    append_env_value(
        &mut yaml,
        "OPERATOR_PERMISSION",
        options.permission.as_str(),
    );
    append_env_value(&mut yaml, "OPERATOR_INITIAL_DESIRED_RELEASE", "none");
    append_env_value(&mut yaml, "OPERATOR_SETUP_METHOD", "manual");
    append_env_value(&mut yaml, "DATA_DIR", "/var/lib/operator");
    if integrated_product_chart {
        // Identity initialization must bind this Operator to the runtime's
        // deployment scope before its readiness endpoint becomes healthy.
        yaml.push_str("            - name: ALIEN_RUNTIME_DEPLOYMENT_LABEL_KEY\n");
        yaml.push_str("              value: {{ default \"alien.dev/deployment\" .Values.logCollector.scope.deploymentLabelKey | quote }}\n");
        yaml.push_str("            - name: ALIEN_RUNTIME_DEPLOYMENT_LABEL_VALUE\n");
        yaml.push_str(
            "              value: {{ include \"deployment.runtimeLabelValue\" . | quote }}\n",
        );
    }
    if supports_readiness {
        append_env_value(&mut yaml, "OPERATOR_READINESS_PORT", "8081");
        if let Some(config_map_name) = identity_initialized_config_map {
            append_env_value(
                &mut yaml,
                "OPERATOR_IDENTITY_INITIALIZED_CONFIGMAP",
                config_map_name,
            );
        }
    }
    if let Some(log_collector) = options.log_collector.as_ref() {
        if options.format == OperatorOutputFormat::HelmTemplate {
            yaml.push_str("            {{- if and .Values.logCollector.enabled (eq (default \"nodeAgent\" .Values.logCollector.mode) \"podApi\") }}\n");
            yaml.push_str(
                "            {{- $podLabelKey := .Values.logCollector.scope.podLabelKey }}\n",
            );
            yaml.push_str(
                "            {{- $podLabelValue := .Values.logCollector.scope.podLabelValue }}\n",
            );
            yaml.push_str("            {{- if ne (empty $podLabelKey) (empty $podLabelValue) }}\n");
            yaml.push_str("              {{- fail \"logCollector.scope.podLabelKey and podLabelValue must be set together\" }}\n");
            yaml.push_str("            {{- end }}\n");
            yaml.push_str("            - name: OPERATOR_POD_LOG_LABEL_KEY\n");
            yaml.push_str("              value: {{ default .Values.logCollector.scope.deploymentLabelKey $podLabelKey | quote }}\n");
            yaml.push_str("            - name: OPERATOR_POD_LOG_LABEL_VALUE\n");
            let default_scope = if integrated_product_chart {
                "include \"deployment.serviceAccountPrefix\" .".to_string()
            } else {
                format!("tpl {} .", helm_string(operator_name))
            };
            let pod_scope = if integrated_product_chart {
                default_scope
            } else {
                format!("default ({default_scope}) .Values.logCollector.scope.deploymentLabelValue")
            };
            yaml.push_str(&format!(
                "              value: {{{{ default ({pod_scope}) $podLabelValue | quote }}}}\n"
            ));
            yaml.push_str("            - name: OPERATOR_POD_LOG_LEGACY_DAEMONSET\n");
            yaml.push_str(&format!(
                "              value: {{{{ tpl {} . | quote }}}}\n",
                helm_string(log_collector_name)
            ));
            if integrated_product_chart {
                yaml.push_str("            - name: OPERATOR_POD_LOG_REPLACEMENT_DAEMONSET\n");
                yaml.push_str("              value: {{ include \"deployment.remoteOperatorLogCollectorDaemonSetName\" . | quote }}\n");
            }
            yaml.push_str("            - name: OPERATOR_POD_LOG_MAX_STREAMS\n");
            yaml.push_str(
                "              value: {{ default 32 .Values.logCollector.maxStreams | quote }}\n",
            );
            yaml.push_str("            {{- end }}\n");
        } else {
            let label_key = log_collector
                .pod_label_key
                .map(str::to_string)
                .unwrap_or_else(|| {
                    branded_tag_key(
                        alien_core::access_request_crd::current_kubernetes_label_domain(
                            options
                                .label_domain
                                .unwrap_or(alien_core::DEFAULT_ALIEN_LABEL_DOMAIN),
                        ),
                        ALIEN_STACK_TAG_KEY,
                    )
                });
            append_env_value(&mut yaml, "OPERATOR_POD_LOG_LABEL_KEY", &label_key);
            append_env_value(
                &mut yaml,
                "OPERATOR_POD_LOG_LABEL_VALUE",
                log_collector.pod_label_value.unwrap_or(operator_name),
            );
            append_env_value(
                &mut yaml,
                "OPERATOR_POD_LOG_LEGACY_DAEMONSET",
                log_collector_name,
            );
        }
    }
    if options.log_collector.is_some() && integrated_product_chart {
        if options.format == OperatorOutputFormat::HelmTemplate {
            yaml.push_str("            {{- if and .Values.logCollector.enabled (eq (default \"nodeAgent\" .Values.logCollector.mode) \"nodeAgent\") }}\n");
        }
        append_env_value(&mut yaml, "OTLP_HOST", "0.0.0.0");
        append_env_value(&mut yaml, "OTLP_PORT", "8080");
        append_env_value(
            &mut yaml,
            "COLLECTOR_TOKEN_FILE",
            "/etc/operator/secrets/collector-token",
        );
        if options.format == OperatorOutputFormat::HelmTemplate {
            append_env_value(
                &mut yaml,
                "COLLECTOR_TOKEN_REVISION",
                "{{ default \"\" .Values.remoteOperator.collectorTokenRevision }}",
            );
            yaml.push_str("            {{- end }}\n");
        }
    }
    if let Some(stack_settings_json) = stack_settings_json {
        append_env_value(&mut yaml, "STACK_SETTINGS", stack_settings_json);
    }
    append_env_value(
        &mut yaml,
        "SYNC_TOKEN_FILE",
        "/etc/operator/secrets/sync-token",
    );
    if options.format == OperatorOutputFormat::HelmTemplate {
        yaml.push_str("            - name: SYNC_TOKEN_REVISION\n");
        yaml.push_str("              value: {{ default 0 .Values.remoteOperator.syncTokenRevision | quote }}\n");
        // An Operator installed on its own declares its operations here.
        // Settings written as `{ "env": "NAME" }` read `operationsEnv`
        // entries, so secrets can come from Kubernetes Secrets.
        yaml.push_str("            {{- with .Values.remoteOperator.operations }}\n");
        yaml.push_str("            - name: OPERATOR_OPERATIONS\n");
        yaml.push_str("              value: {{ toJson . | quote }}\n");
        yaml.push_str("            {{- end }}\n");
        yaml.push_str("            {{- with .Values.remoteOperator.operationsEnv }}\n");
        yaml.push_str("            {{- toYaml . | nindent 12 }}\n");
        yaml.push_str("            {{- end }}\n");
    }
    append_env_value(
        &mut yaml,
        "OPERATOR_ENCRYPTION_KEY_FILE",
        "/etc/operator/secrets/encryption-key",
    );
    append_env_value(&mut yaml, "SYNC_INTERVAL", "30");
    if supports_readiness || options.log_collector.is_some() {
        yaml.push_str("          ports:\n");
    }
    if supports_readiness {
        yaml.push_str("            - name: readiness\n");
        yaml.push_str("              containerPort: 8081\n");
    }
    if options.log_collector.is_some() {
        if options.format == OperatorOutputFormat::HelmTemplate {
            yaml.push_str("            {{- if and .Values.logCollector.enabled (eq (default \"nodeAgent\" .Values.logCollector.mode) \"nodeAgent\") }}\n");
        }
        yaml.push_str("            - name: http\n");
        yaml.push_str("              containerPort: 8080\n");
        if options.format == OperatorOutputFormat::HelmTemplate {
            yaml.push_str("            {{- end }}\n");
        }
    }
    if supports_readiness {
        yaml.push_str("          readinessProbe:\n");
        yaml.push_str("            httpGet:\n");
        yaml.push_str("              path: /ready\n");
        yaml.push_str("              port: readiness\n");
        yaml.push_str("            periodSeconds: 2\n");
        yaml.push_str("            failureThreshold: 150\n");
    }
    yaml.push_str("          volumeMounts:\n");
    yaml.push_str("            - name: credentials\n");
    yaml.push_str("              mountPath: /etc/operator/secrets\n");
    yaml.push_str("              readOnly: true\n");
    yaml.push_str("            - name: identity\n");
    yaml.push_str("              mountPath: /var/lib/operator\n");
    yaml.push_str("            - name: tmp\n");
    yaml.push_str("              mountPath: /tmp\n");
    yaml.push_str("          resources:\n");
    yaml.push_str("            requests:\n");
    yaml.push_str("              cpu: 50m\n");
    yaml.push_str("              memory: 128Mi\n");
    yaml.push_str("            limits:\n");
    yaml.push_str("              cpu: 500m\n");
    yaml.push_str("              memory: 512Mi\n");
    yaml.push_str("      volumes:\n");
    yaml.push_str("        - name: credentials\n");
    yaml.push_str("          secret:\n");
    yaml.push_str(&format!(
        "            secretName: {}\n",
        yaml_string(credentials_secret_name)
    ));
    yaml.push_str("            defaultMode: 384\n");
    yaml.push_str("        - name: identity\n");
    yaml.push_str("          persistentVolumeClaim:\n");
    yaml.push_str(&format!(
        "            claimName: {}\n",
        yaml_string(identity_pvc_name)
    ));
    yaml.push_str("        - name: tmp\n");
    yaml.push_str("          emptyDir:\n");
    yaml.push_str("            sizeLimit: 64Mi\n");
    yaml
}

fn operator_service_doc(
    namespace: &str,
    operator_name: &str,
    labels: &BTreeMap<String, String>,
) -> String {
    let mut yaml = operator_metadata_doc("v1", "Service", namespace, operator_name, labels);
    yaml.push_str("spec:\n");
    yaml.push_str("  type: ClusterIP\n");
    yaml.push_str("  selector:\n");
    append_operator_selector_labels(&mut yaml, labels, 4);
    // The collector shares the release labels but cannot receive Operator logs.
    yaml.push_str("    app.kubernetes.io/component: operator\n");
    yaml.push_str("  ports:\n");
    yaml.push_str("    - name: http\n");
    yaml.push_str("      port: 8080\n");
    yaml.push_str("      targetPort: http\n");
    yaml
}

fn operator_log_collector_service_account_doc(
    namespace: &str,
    collector_name: &str,
    labels: &BTreeMap<String, String>,
) -> String {
    let mut yaml = operator_metadata_doc("v1", "ServiceAccount", namespace, collector_name, labels);
    yaml.push_str("automountServiceAccountToken: true\n");
    yaml
}

fn operator_log_collector_role_doc(
    namespace: &str,
    collector_name: &str,
    labels: &BTreeMap<String, String>,
) -> String {
    let mut yaml = operator_metadata_doc(
        "rbac.authorization.k8s.io/v1",
        "Role",
        namespace,
        collector_name,
        labels,
    );
    yaml.push_str("rules:\n");
    yaml.push_str("  - apiGroups: [\"\"]\n");
    yaml.push_str("    resources: [\"pods\"]\n");
    yaml.push_str("    verbs: [\"get\", \"list\", \"watch\"]\n");
    yaml
}

fn operator_log_collector_role_binding_doc(
    namespace: &str,
    collector_name: &str,
    labels: &BTreeMap<String, String>,
) -> String {
    let mut yaml = operator_metadata_doc(
        "rbac.authorization.k8s.io/v1",
        "RoleBinding",
        namespace,
        collector_name,
        labels,
    );
    yaml.push_str("roleRef:\n");
    yaml.push_str("  apiGroup: rbac.authorization.k8s.io\n");
    yaml.push_str("  kind: Role\n");
    yaml.push_str(&format!("  name: {}\n", yaml_string(collector_name)));
    yaml.push_str("subjects:\n");
    yaml.push_str("  - kind: ServiceAccount\n");
    yaml.push_str(&format!("    name: {}\n", yaml_string(collector_name)));
    yaml.push_str(&format!("    namespace: {}\n", yaml_string(namespace)));
    yaml
}

fn operator_log_collector_configmap_doc(
    namespace: &str,
    operator_name: &str,
    collector_name: &str,
    observed_namespace: &str,
    labels: &BTreeMap<String, String>,
    collector: &OperatorLogCollectorOptions<'_>,
    default_scope: (&str, &str),
    helm_template: bool,
) -> String {
    let mut yaml = operator_metadata_doc("v1", "ConfigMap", namespace, collector_name, labels);
    yaml.push_str("data:\n");
    yaml.push_str("  collector.conf: |\n");
    yaml.push_str("    [SERVICE]\n");
    yaml.push_str("        Flush        2\n");
    yaml.push_str("        Log_Level    info\n");
    yaml.push_str("        Parsers_File parsers.conf\n");
    yaml.push_str("        storage.path /buffers\n");
    yaml.push_str("        storage.sync normal\n");
    yaml.push_str("        storage.backlog.mem_limit 64M\n\n");
    yaml.push_str("    [INPUT]\n");
    yaml.push_str("        Name              tail\n");
    // The Kubernetes filter's default tag parser reads the symlink filename in
    // /var/log/containers. Files under /var/log/pods cannot supply its metadata.
    yaml.push_str(&format!(
        "        Path              /var/log/containers/*_{}_*.log\n",
        observed_namespace
    ));
    yaml.push_str("        Path_Key          filename\n");
    // Built-in multiline parsers auto-detect the runtime log format: `cri` for
    // containerd (EKS/GKE/AKS, k8s >=1.24) and `docker` for the docker-json format
    // used by Docker-runtime clusters (Docker Desktop, OrbStack, legacy on-prem).
    yaml.push_str("        multiline.parser  docker, cri\n");
    yaml.push_str("        Tag               kube.*\n");
    yaml.push_str(&format!(
        "        DB                /buffers/{collector_name}.db\n"
    ));
    yaml.push_str("        Mem_Buf_Limit     64MB\n");
    yaml.push_str("        Skip_Long_Lines   On\n");
    yaml.push_str("        Read_from_Head    On\n");
    yaml.push_str("        Refresh_Interval  5\n");
    yaml.push_str("        storage.type      filesystem\n\n");
    yaml.push_str("    [FILTER]\n");
    yaml.push_str("        Name                kubernetes\n");
    yaml.push_str("        Match               kube.*\n");
    yaml.push_str("        Merge_Log           Off\n");
    yaml.push_str("        Keep_Log            On\n");
    yaml.push_str("        Labels              On\n");
    yaml.push_str("        Annotations         Off\n\n");
    yaml.push_str("    [FILTER]\n");
    yaml.push_str("        Name                grep\n");
    yaml.push_str("        Match               kube.*\n");
    yaml.push_str(
        "        Exclude             $kubernetes['labels']['alien.dev/log-collector-exclude'] ^true$\n\n",
    );
    let label_key = collector.pod_label_key.unwrap_or(default_scope.0);
    let label_value = collector.pod_label_value.unwrap_or(default_scope.1);
    let label_pattern = if helm_template && collector.pod_label_value.is_none() {
        label_value.to_string()
    } else {
        label_value.replace('.', "\\.")
    };
    yaml.push_str("    [FILTER]\n");
    yaml.push_str("        Name                grep\n");
    yaml.push_str("        Match               kube.*\n");
    yaml.push_str(&format!(
        "        Regex               $kubernetes['labels']['{label_key}'] ^{label_pattern}$\n\n"
    ));
    yaml.push_str("    [OUTPUT]\n");
    yaml.push_str("        Name          http\n");
    // Without a Match the router never routes the tailed kube.* records to this
    // output ("NO match for http.0 output instance"), so no pod logs are shipped.
    yaml.push_str("        Match         kube.*\n");
    yaml.push_str(&format!(
        "        Host          {operator_name}.{namespace}.svc.cluster.local\n"
    ));
    yaml.push_str("        Port          8080\n");
    yaml.push_str("        URI           /internal/logs\n");
    yaml.push_str("        Format        json\n");
    yaml.push_str("        Json_Date_Key observed_at\n");
    yaml.push_str("        Header        Authorization Bearer ${COLLECTOR_TOKEN}\n\n");
    yaml.push_str("  parsers.conf: |\n");
    yaml.push_str("    [PARSER]\n");
    yaml.push_str("        Name        cri\n");
    yaml.push_str("        Format      regex\n");
    yaml.push_str(
        "        Regex       ^(?<time>[^ ]+) (?<stream>stdout|stderr) (?<logtag>[^ ]*) (?<log>.*)$\n",
    );
    yaml.push_str("        Time_Key    time\n");
    yaml.push_str("        Time_Format %Y-%m-%dT%H:%M:%S.%L%z\n");
    yaml
}

fn operator_log_collector_daemonset_doc(
    namespace: &str,
    collector_name: &str,
    credentials_secret_name: &str,
    image: &str,
    labels: &BTreeMap<String, String>,
    format: OperatorOutputFormat,
) -> String {
    let daemonset_name = match format {
        OperatorOutputFormat::HelmTemplate => {
            "{{ include \"deployment.remoteOperatorLogCollectorDaemonSetName\" . }}".to_string()
        }
        OperatorOutputFormat::RawManifest => format!("{collector_name}-v2"),
    };
    let include_credential_revision = format == OperatorOutputFormat::HelmTemplate;
    let mut yaml =
        operator_metadata_doc("apps/v1", "DaemonSet", namespace, &daemonset_name, labels);
    yaml.push_str("spec:\n");
    yaml.push_str("  selector:\n");
    yaml.push_str("    matchLabels:\n");
    append_operator_selector_labels(&mut yaml, labels, 6);
    yaml.push_str("  template:\n");
    yaml.push_str("    metadata:\n");
    yaml.push_str("      labels:\n");
    append_operator_labels(&mut yaml, labels, 8);
    if include_credential_revision {
        yaml.push_str("      annotations:\n");
        yaml.push_str("        checksum/log-collector-scope: {{ toJson .Values.logCollector.scope | sha256sum | quote }}\n");
    }
    yaml.push_str("    spec:\n");
    yaml.push_str(&format!(
        "      serviceAccountName: {}\n",
        yaml_string(collector_name)
    ));
    yaml.push_str("      tolerations:\n");
    yaml.push_str("        - operator: Exists\n");
    yaml.push_str("      securityContext:\n");
    yaml.push_str("        seccompProfile:\n");
    yaml.push_str("          type: RuntimeDefault\n");
    yaml.push_str("      containers:\n");
    yaml.push_str("        - name: collector\n");
    yaml.push_str(&format!("          image: {}\n", yaml_string(image)));
    if include_credential_revision {
        yaml.push_str("          imagePullPolicy: {{ .Values.logCollector.image.pullPolicy }}\n");
    } else {
        yaml.push_str("          imagePullPolicy: IfNotPresent\n");
    }
    yaml.push_str("          securityContext:\n");
    yaml.push_str("            allowPrivilegeEscalation: false\n");
    yaml.push_str("            readOnlyRootFilesystem: true\n");
    yaml.push_str("            capabilities:\n");
    yaml.push_str("              drop: [ALL]\n");
    yaml.push_str("          args: [\"-c\", \"/collector/etc/collector.conf\"]\n");
    yaml.push_str("          env:\n");
    yaml.push_str("            - name: COLLECTOR_TOKEN\n");
    yaml.push_str("              valueFrom:\n");
    yaml.push_str("                secretKeyRef:\n");
    yaml.push_str(&format!(
        "                  name: {}\n",
        yaml_string(credentials_secret_name)
    ));
    yaml.push_str("                  key: collector-token\n");
    if include_credential_revision {
        yaml.push_str("            - name: COLLECTOR_TOKEN_REVISION\n");
        yaml.push_str(
            "              value: {{ default \"\" .Values.remoteOperator.collectorTokenRevision | quote }}\n",
        );
    }
    yaml.push_str("          volumeMounts:\n");
    yaml.push_str("            - name: config\n");
    yaml.push_str("              mountPath: /collector/etc\n");
    yaml.push_str("              readOnly: true\n");
    yaml.push_str("            - name: varlog\n");
    yaml.push_str("              mountPath: /var/log\n");
    yaml.push_str("              readOnly: true\n");
    // Docker-runtime clusters symlink /var/log/pods/.../*.log to the json log files
    // under /var/lib/docker/containers, so the symlink targets must be mounted too or
    // fluent-bit reads nothing. Harmless on containerd nodes (DirectoryOrCreate).
    yaml.push_str("            - name: dockercontainers\n");
    yaml.push_str("              mountPath: /var/lib/docker/containers\n");
    yaml.push_str("              readOnly: true\n");
    yaml.push_str("            - name: buffers\n");
    yaml.push_str("              mountPath: /buffers\n");
    if include_credential_revision {
        yaml.push_str("          resources:\n");
        yaml.push_str("            {{- toYaml .Values.logCollector.resources | nindent 12 }}\n");
    }
    yaml.push_str("      volumes:\n");
    yaml.push_str("        - name: config\n");
    yaml.push_str("          configMap:\n");
    yaml.push_str(&format!(
        "            name: {}\n",
        yaml_string(collector_name)
    ));
    yaml.push_str("        - name: varlog\n");
    yaml.push_str("          hostPath:\n");
    yaml.push_str("            path: /var/log\n");
    yaml.push_str("            type: Directory\n");
    yaml.push_str("        - name: dockercontainers\n");
    yaml.push_str("          hostPath:\n");
    yaml.push_str("            path: /var/lib/docker/containers\n");
    yaml.push_str("            type: DirectoryOrCreate\n");
    yaml.push_str("        - name: buffers\n");
    yaml.push_str("          emptyDir: {}\n");
    yaml
}

fn operator_metadata_doc(
    api_version: &str,
    kind: &str,
    namespace: &str,
    name: &str,
    labels: &BTreeMap<String, String>,
) -> String {
    let mut yaml = String::new();
    yaml.push_str(&format!("apiVersion: {}\n", yaml_string(api_version)));
    yaml.push_str(&format!("kind: {}\n", yaml_string(kind)));
    yaml.push_str("metadata:\n");
    yaml.push_str(&format!("  name: {}\n", yaml_string(name)));
    yaml.push_str(&format!("  namespace: {}\n", yaml_string(namespace)));
    yaml.push_str("  labels:\n");
    append_operator_labels(&mut yaml, labels, 4);
    yaml
}

fn append_operator_selector_labels(
    yaml: &mut String,
    labels: &BTreeMap<String, String>,
    indent: usize,
) {
    for key in ["app.kubernetes.io/name", "app.kubernetes.io/instance"] {
        if let Some(value) = labels.get(key) {
            yaml.push_str(&format!(
                "{}{}: {}\n",
                " ".repeat(indent),
                yaml_key(key),
                yaml_string(value)
            ));
        }
    }
}

fn append_operator_labels(yaml: &mut String, labels: &BTreeMap<String, String>, indent: usize) {
    for (key, value) in labels {
        yaml.push_str(&format!(
            "{}{}: {}\n",
            " ".repeat(indent),
            yaml_key(key),
            yaml_string(value)
        ));
    }
}

fn append_env_value(yaml: &mut String, name: &str, value: &str) {
    yaml.push_str(&format!("            - name: {}\n", yaml_string(name)));
    yaml.push_str(&format!("              value: {}\n", yaml_string(value)));
}

/// Result of dispatching every stack resource through the
/// `HelmRegistry`. Aggregated values land in `values.yaml`; extra
/// templates land under `templates/`.
#[derive(Debug, Default)]
struct ChartAnalysis {
    service_accounts: BTreeSet<String>,
    service_account_rbac: BTreeMap<String, Vec<KubernetesRoleRule>>,
    infrastructure: Vec<InfrastructureValue>,
    postgres: serde_json::Value,
    services: Vec<ServiceValue>,
    extra_templates: IndexMap<String, String>,
    /// The stack has a Sandbox, so application pods must reach the session broker the
    /// operator serves: the operator needs a Service and must know its address.
    sandbox_broker: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KubernetesRoleRule {
    api_groups: Vec<&'static str>,
    resources: Vec<&'static str>,
    verbs: Vec<&'static str>,
}

impl ChartAnalysis {
    /// Reads what a chart needs from `stack`. With `registry`, it also runs each frozen
    /// resource's Helm emitter; without one, it skips them, for callers that read only the
    /// stack's service accounts and services.
    fn from_stack(stack: &Stack, registry: Option<&HelmRegistry>) -> Result<Self> {
        let mut analysis = Self {
            postgres: crate::postgres::values(stack),
            ..Self::default()
        };
        if let Some(access) = crate::emitters::sandbox_gateway_access::template(stack)? {
            analysis
                .extra_templates
                .insert("sandbox-gateway-access.yaml".into(), access);
        }

        let mut service_accounts = stack
            .permission_profiles()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        let service_account_rbac = stack
            .permission_profiles()
            .iter()
            .filter_map(|(name, profile)| {
                let rules = kubernetes_rbac_rules_for_permission_profile(profile);
                (!rules.is_empty()).then(|| (name.clone(), rules))
            })
            .collect::<BTreeMap<_, _>>();

        let names = IndexMap::new();
        let stack_settings = StackSettings::default();

        for (resource_id, entry) in stack.resources() {
            if let Some(function) = entry.config.downcast_ref::<Worker>() {
                fail_if_worker_source_remains(resource_id, function)?;
                service_accounts.insert(function.permissions.clone());
                if !function.public_endpoints.is_empty() {
                    analysis.services.push(ServiceValue {
                        id: resource_id.clone(),
                        component: "worker".to_string(),
                        target_port: 8080,
                    });
                }
            }
            if let Some(container) = entry.config.downcast_ref::<Container>() {
                fail_if_container_source_remains(resource_id, container)?;
                if container.egress.is_some() {
                    // A sandbox's own probe (which names the sandbox RuntimeClass) wins.
                    analysis
                        .extra_templates
                        .entry("sandbox-cni-probe.yaml".into())
                        .or_insert_with(|| crate::emitters::sandbox_cni::template(false));
                }
                if let Some(endpoint) = container.public_endpoints.first() {
                    analysis.services.push(ServiceValue {
                        id: resource_id.clone(),
                        component: "container".to_string(),
                        target_port: endpoint.port,
                    });
                }
            }
            if let Some(build) = entry.config.downcast_ref::<alien_core::Build>() {
                service_accounts.insert(build.permissions.clone());
            }
            if entry.config.downcast_ref::<alien_core::Sandbox>().is_some() {
                analysis.sandbox_broker = true;
            }
            if let Some(daemon) = entry.config.downcast_ref::<Daemon>() {
                fail_if_daemon_source_remains(resource_id, daemon)?;
            }

            // Frozen resources contribute operator-local infrastructure bindings; live
            // (workload) resources do not — they ARE the workload. A sandbox is the exception:
            // its NetworkPolicy, broker RBAC, RuntimeClass helper and CNI probe belong to the chart
            // whichever lifecycle it has (the Operator creates the pods, the chart owns the rules
            // that confine them), and the deployment template refers to the helper unconditionally.
            let is_sandbox = entry.config.downcast_ref::<alien_core::Sandbox>().is_some();
            if entry.lifecycle != ResourceLifecycle::Frozen && !is_sandbox {
                continue;
            }

            let Some(registry) = registry else {
                continue;
            };
            let resource_type = entry.config.resource_type();
            stack.check_setup_format(
                resource_id,
                &resource_type,
                SetupFormat::Helm,
                Platform::Kubernetes,
            )?;
            // A custom type whose descriptor lists Helm must have its emitter.
            let emitter = if stack.descriptor(&resource_type).is_some() {
                Some(registry.require(&resource_type, Platform::Kubernetes)?)
            } else {
                registry.emitter(&resource_type, Platform::Kubernetes)
            };
            let Some(emitter) = emitter else {
                continue;
            };

            let ctx = EmitContext {
                stack,
                resource: entry,
                resource_id,
                platform: Platform::Kubernetes,
                targets_kubernetes: true,
                stack_settings: &stack_settings,
                names: &names,
                // The chart runs no verifier: Kubernetes installs have none.
                pins: &alien_core::SetupPins::default(),
            };
            let HelmFragment {
                infrastructure,
                extra_templates,
            } = emitter.emit(&ctx)?;
            if let Some(value) = infrastructure {
                analysis.infrastructure.push(value);
            }
            for (path, contents) in extra_templates {
                analysis.extra_templates.insert(path, contents);
            }
        }

        analysis.service_accounts = service_accounts;
        analysis.service_account_rbac = service_account_rbac;
        Ok(analysis)
    }
}

fn kubernetes_rbac_rules_for_permission_profile(
    profile: &alien_core::PermissionProfile,
) -> Vec<KubernetesRoleRule> {
    let mut secret_verbs = BTreeSet::new();
    let mut needs_jobs = false;

    for permission in profile.0.values().flatten() {
        match permission.id() {
            "vault/data-read" => {
                secret_verbs.extend(["get", "list", "watch"]);
            }
            "vault/data-write" => {
                secret_verbs.extend([
                    "get", "list", "watch", "create", "update", "patch", "delete",
                ]);
            }
            "build/execute" => {
                needs_jobs = true;
            }
            _ => {}
        }
    }

    let mut rules = Vec::new();
    if !secret_verbs.is_empty() {
        rules.push(KubernetesRoleRule {
            api_groups: vec![""],
            resources: vec!["secrets"],
            verbs: secret_verbs.into_iter().collect(),
        });
    }
    if needs_jobs {
        rules.push(KubernetesRoleRule {
            api_groups: vec!["batch"],
            resources: vec!["jobs"],
            verbs: vec!["get", "list", "watch", "create", "delete"],
        });
    }

    rules
}

fn fail_if_worker_source_remains(resource_id: &str, worker: &Worker) -> Result<()> {
    if matches!(&worker.code, WorkerCode::Source { .. }) {
        return Err(AlienError::new(ErrorData::GenericError {
            message: format!(
                "Worker '{resource_id}' still has source code before Helm chart generation; build and inject an image first"
            ),
        }));
    }
    Ok(())
}

fn fail_if_container_source_remains(resource_id: &str, container: &Container) -> Result<()> {
    if matches!(&container.code, ContainerCode::Source { .. }) {
        return Err(AlienError::new(ErrorData::GenericError {
            message: format!(
                "Container '{resource_id}' still has source code before Helm chart generation; build and inject an image first"
            ),
        }));
    }
    Ok(())
}

fn fail_if_daemon_source_remains(resource_id: &str, daemon: &Daemon) -> Result<()> {
    if matches!(&daemon.code, DaemonCode::Source { .. }) {
        return Err(AlienError::new(ErrorData::GenericError {
            message: format!(
                "Daemon '{resource_id}' still has source code before Helm chart generation; build and inject an image first"
            ),
        }));
    }
    Ok(())
}

#[derive(Debug)]
struct ServiceValue {
    id: String,
    component: String,
    target_port: u16,
}

fn to_stable_pretty_json<T: Serialize>(value: &T) -> alien_error::Result<String> {
    let value = serde_json::to_value(value).into_alien_error()?;
    serde_json::to_string_pretty(&sort_json_object_keys(value)).into_alien_error()
}

fn to_stable_json<T: Serialize>(value: &T) -> alien_error::Result<String> {
    let value = serde_json::to_value(value).into_alien_error()?;
    serde_json::to_string(&sort_json_object_keys(value)).into_alien_error()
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

fn chart_yaml(chart_name: &str, stack: &Stack) -> String {
    format!(
        "apiVersion: v2\nname: {chart_name}\ndescription: Deployment chart for {stack_id}\ntype: application\nversion: 0.1.0\nappVersion: \"0.1.0\"\n",
        stack_id = stack.id()
    )
}

fn values_yaml(analysis: &ChartAnalysis, stack_settings: &StackSettings) -> Result<String> {
    let mut yaml = String::new();
    yaml.push_str(
        r#"management:
  token: ""
  # One-hour, one-use code that enrolls the Operator for a registered
  # deployment, instead of token. The Operator then keeps its own key, which
  # it replaces every day. Requires deploymentId, audience and persistence.
  # Once the Operator is enrolled it ignores the code, so applying the same
  # values again changes nothing.
  enrollmentCode: ""
  # Keep the code out of Git: name a Secret you created, and the key that holds
  # the code. Used instead of enrollmentCode. The chart cannot read that Secret to
  # build the bootstrap image pull credential, so give runtime.imagePullSecrets too.
  enrollmentCodeSecret:
    name: ""
    key: enrollment-code
  # The manager audience returned with the enrollment code.
  audience: ""
  name: ""
  # Resolved management endpoint captured when this package was built.
  defaultUrl: ""
  # Override the captured or installed endpoint when routing changes. The Operator sends its
  # deployment token to this URL: use https. An http URL still works; the Operator and
  # NOTES.txt warn about it.
  url: ""
  # Leave unset to create a deployment from the bootstrap token.
  deploymentId: null
  setupItem: deployment
  updates: auto
  telemetry: auto
  healthChecks: "on"

inputValues: {}

global:
  # Pull every image from this registry (host[/path]) instead of the public
  # ones: the Operator, its hooks and probes, the log collector and the
  # application's workloads. Copy the images there first, keeping each one's digest.
  imageRegistry: ""

runtime:
  image:
    repository: registry.example.com/deployment/operator
    tag: latest
    # Set to run the Operator by digest (sha256:...); it wins over the tag.
    # A chart that embeds its own Operator image runs that tag and digest, whatever
    # earlier values (helm upgrade --reuse-values) carry; only the repository is taken
    # from here, so a mirror that copies by digest works. To run a different Operator
    # tag, set pin: true.
    digest: ""
    # Set true to run exactly the repository and tag (with its @sha256 digest) given here, for
    # example a newer Operator or a hotfix build.
    pin: false
    pullPolicy: IfNotPresent
    # Pull the Operator image with management.token (for an image served by
    # the manager this chart connects to).
    pullWithManagementToken: false
    # Follow the Operator image the manager targets, so upgrades need no helm
    # upgrade. The Deployment is Recreate: the running pod stops before the
    # new one starts. Off by default: the Operator then changes only with the
    # chart version. Set true to let the Operator update itself.
    # Ignored when `digest` is set: a pinned Operator stays on that digest.
    selfUpdate: false
  # Pull secrets for the Operator and for the application's workloads (added
  # to their ServiceAccounts), for images in a registry that needs credentials.
  imagePullSecrets: []
  podLabels: {}
  podAnnotations: {}
  automountServiceAccountToken: true
  encryption:
    # Optional: a stable 64-character hex key for the Operator's saved state. Empty lets
    # the Operator create one on first start. The Operator never replaces a key it has;
    # a different key here than the one in use stops the install.
    key: ""
  replicas: 1
  # Renders the cluster-enforced restart: the admission policy that limits the Operator's
  # workload `patch` to a restart, the probe that proves the cluster enforces it before the grant
  # exists, and the grant itself. They are cluster-scoped objects (a ValidatingAdmissionPolicy and
  # its binding) plus a Role and Job objects in `default`, so an installer that is only an admin of
  # the install namespace cannot apply them. Set false for such an install: nothing of it is
  # rendered, the Operator gets no workload `patch`, and a restart operation is refused with an
  # error saying it is not available. Applies only to a chart that grants a restart.
  workloadRestartPolicy: true
  resources:
    requests:
      cpu: 100m
      memory: 128Mi
    limits:
      memory: 512Mi
  api:
    enabled: false
    bindHost: 0.0.0.0
    port: 8080
    service:
      type: ClusterIP
  probes:
    liveness:
      enabled: true
      path: /health
      initialDelaySeconds: 10
      periodSeconds: 10
      timeoutSeconds: 2
      failureThreshold: 3
    readiness:
      enabled: true
      path: /health
      initialDelaySeconds: 5
      periodSeconds: 10
      timeoutSeconds: 2
      failureThreshold: 3
  security:
    podSecurityContext:
      runAsNonRoot: true
      runAsUser: 10001
      runAsGroup: 10001
      fsGroup: 10001
      fsGroupChangePolicy: OnRootMismatch
      seccompProfile:
        type: RuntimeDefault
    containerSecurityContext:
      allowPrivilegeEscalation: false
      readOnlyRootFilesystem: true
      capabilities:
        drop:
          - ALL
  tmp:
    enabled: true
    sizeLimit: 256Mi
  data:
    mountPath: /var/lib/deployment-operator
    persistence:
      # Required for bootstrap identity and durable local runtime state.
      enabled: true
      existingClaim: ""
      storageClassName: ""
      # The install lists StorageClasses (cluster-wide read) to fail early, naming the fix, when the
      # identity claim could never bind. Helm cannot skip a refused lookup, so an installer without
      # cluster-wide read access sets this to false.
      storageClassCheck: true
      accessModes:
        - ReadWriteOnce
      size: 1Gi
  scheduling:
    nodeSelector: {}
    tolerations: []
    affinity: {}
    topologySpreadConstraints: []
    priorityClassName: ""
    runtimeClassName: ""
  # Scheduling priority of the workloads the Operator creates. The stack declares a level per
  # container or daemon (critical, high, normal, low); each level maps to a PriorityClass here.
  # An empty entry leaves workloads at that level without a PriorityClass. Nothing changes for
  # existing installs until an entry is set.
  workloadPriority:
    # Create one PriorityClass per level named <release>-<hash>-<level> (the hash is derived from namespace and release), for clusters without their
    # own. Needs cluster-scoped write rights from whoever runs helm, never the Operator.
    create: false
    classes:
      critical: ""
      high: ""
      normal: ""
      low: ""
  pdb:
    enabled: false
    minAvailable: 1
  # Off by default. When enabled, `mode: open` (the default) keeps the Operator Pod
  # reachable and unrestricted; `mode: restricted` limits it. Restricted ingress allows Pods in the release
  # namespace to reach the Operator API port (log collectors, linked workloads). Egress
  # allows DNS, the TCP ports in egress.ports and the port of management.url when it names
  # one. The defaults are HTTPS (443: the manager, the registry, cloud APIs) and 6443 (the
  # Kubernetes API server on clusters that expose it there). Add the ports of your bindings
  # (a database 5432, a cache 6379) to egress.ports, or other rules to extraRules.
  networkPolicy:
    enabled: false
    mode: open
    # The cluster's DNS. Set clusterIPs to the DNS Service address (`kubectl -n kube-system
    # get svc kube-dns`), and the node-local DNS address if the cluster has one: on EKS Auto
    # Mode and with node-local DNS the resolver is not a Pod you can select.
    dns:
      namespace: kube-system
      podLabels:
        k8s-app: kube-dns
      clusterIPs: []
    ingress:
      enabled: true
      extraRules: []
    egress:
      enabled: true
      ports: [443, 6443]
      extraRules: []
  cleanup:
    onUninstall:
      enabled: true
      deletePersistentVolumeClaims: false
      helmHistoryBackend: secret
      image:
        repository: alpine/k8s
        tag: "1.32.0"
        pullPolicy: IfNotPresent

logCollector:
  enabled: false
  # podApi: the Operator reads selected Pod logs through the namespaced API.
  # nodeAgent: a Fluent Bit DaemonSet reads selected Pod logs on each node.
  mode: nodeAgent
  maxStreams: 32
  # nodeAgent only. Pull secrets for the collector image; defaults to runtime.imagePullSecrets.
  imagePullSecrets: []
  image:
    repository: fluent/fluent-bit
    tag: "3.2@sha256:d6dec000c4929a439562525728c708f6e99800d7ddc82efd6aa4f45f3a20b562"
    pullPolicy: IfNotPresent
  resources:
    requests:
      cpu: 50m
      memory: 64Mi
    limits:
      memory: 256Mi
  scope:
    deploymentLabelKey: "alien.dev/deployment"
    legacyDeploymentLabelKey: ""
    deploymentLabelValue: ""
    # For an observed workload that lacks the deployment label, set both fields.
    podLabelKey: ""
    podLabelValue: ""

heartbeat:
  collection:
    nodes:
      enabled: true

airgapped:
  # No connection to the manager: targets arrive in bundles installed with
  # the deploy CLI's `sync` command, which also carries state and telemetry back. Needs
  # management.deploymentId from the bundle.
  enabled: false
  # Public key (ed25519:...) bundles must be signed with. Set by the first
  # `sync --trusted-key` of the deploy CLI, and checked on every later one.
  bundleSigningKey: ""
  # The vendor's bundle key chain, once a bundle has carried it. Set and
  # extended by the deploy CLI's `sync`; from then on it decides which keys
  # bundles must be signed with.
  bundleKeys: []

clusterBootstrap:
  metricsServer:
    enabled: false
    image: registry.k8s.io/metrics-server/metrics-server:v0.8.1
  storageClass:
    default:
      enabled: false
      name: ""
      provisioner: ""
      parameters: {}
  ingress:
    eksAutoMode:
      enabled: false
      name: alb
      controller: eks.amazonaws.com/alb
      scheme: internet-facing
      subnetIds: []
    azureApplicationGatewayForContainers:
      enabled: false
      applicationLoadBalancer:
        name: ""
        namespace: ""
        associationSubnetId: ""
  compute:
    eksAutoMode:
      arm64NodePool:
        enabled: false
        name: general-purpose-arm64
        nodeClassName: default
        capacityType: on-demand
        instanceCategories:
          - c
          - m
          - r
        minInstanceGeneration: "5"
        limits:
          cpu: "1000"
          memory: 1000Gi

"#,
    );

    append_service_accounts(&mut yaml, analysis);
    append_stack_settings(&mut yaml, stack_settings)?;
    yaml.push_str("\ninfrastructure: null\ninfrastructureExistingSecret: \"\"\n\n# The Operator Role can manage Ingresses, Gateways, HTTPRoutes and load balancer health\n# checks for the stack's public endpoints. Set false when stackSettings.kubernetes.exposure\n# is disabled, so the Role doesn't carry them.\nrbac:\n  routing:\n    enabled: true\n\nbasePlatform: null\nbasePlatformConfig:\n  gcp:\n    projectId: \"\"\n    region: \"\"\n  aws:\n    region: \"\"\n  azure:\n    location: \"\"\n    subscriptionId: \"\"\n    tenantId: \"\"\nserviceAccountPrefix: \"\"\nmanagerServiceAccount:\n  annotations: {}\n  labels: {}\n");
    append_services(&mut yaml, analysis);
    yaml.push_str("\npublicEndpoints: {}\n");

    yaml.push_str(
        r#"
persistentStorage:
  storageClassName: ""

ephemeralStorage:
  nodeSelector: {}
"#,
    );
    if analysis.sandbox_broker {
        yaml.push_str(
            r#"
# Where sandbox sessions run. The sandbox runtime is the cluster's own vendor runtime; the
# Operator only checks that the class exists and is sandboxed.
sandbox:
  # RuntimeClass every sandbox pod uses. Empty picks it from the Kubernetes version: EKS uses
  # `isolated-sandbox` (AWS Nitro Sandboxes), GKE uses `gvisor`. Set it on any other cluster
  # (AKS: `kata-vm-isolation`; on-premises: the gVisor or Kata class your administrator installed).
  runtimeClassName: ""
  # Namespace for sandbox pods, their warm pool, NetworkPolicy and Secrets. Empty (the default)
  # keeps them in the release namespace. The chart never creates this namespace: an administrator
  # makes it, and a sandbox whose image starts as root needs it to admit Pod Security `baseline`:
  #   kubectl create namespace <name> && kubectl label namespace <name> pod-security.kubernetes.io/enforce=baseline
  # The release namespace can then stay `restricted`. If the namespace does not exist, the install
  # fails with Helm's `namespaces "<name>" not found`: run the commands above, then install again.
  namespace: ""
  # Extra scheduling for sandbox pods, applied on top of what the RuntimeClass itself sets.
  # The sandbox agent is amd64 only: a `kubernetes.io/arch` other than `amd64` is refused.
  nodeSelector: {}
  tolerations: []
  # Idle pods kept ready so a create starts in seconds. A create never fails because the pool is
  # empty: it starts a pod on demand, which takes as long as the node and image pull need.
  warmPoolSize: 2
  # Network probe image (repository[:tag][@digest]). Empty uses the pinned default; an air-gapped
  # install sets it to the copy in its registry mirror.
  cniProbeImage: ""
  # Lets the Operator read the cluster DNS Service (`kube-system/kube-dns`) through a one-object Role
  # in `kube-system`, so the sandbox gateway resolves names through it. That matters on a cluster whose
  # resolver is a node-local cache at a link-local address (AKS LocalDNS). `auto` renders the Role
  # except on Google Kubernetes Engine, where a managed `kube-system` can refuse it; `true` and `false`
  # force it. With no Role the gateway keeps the cluster's resolver and still deploys.
  readClusterDNS: auto
  # The nameserver address(es) pods get in /etc/resolv.conf (the kubelet's clusterDNS). Required
  # when a sandbox uses `allow` egress: the sandbox policy admits UDP and TCP port 53 to exactly
  # these addresses and nothing else on private ranges. Find it with:
  #   kubectl run dns-probe --rm -i --restart=Never --image=busybox -- grep nameserver /etc/resolv.conf
  # (The .10 address of the cluster's service range, e.g. 10.100.0.10 or 172.20.0.10; EKS Auto Mode has no kube-dns Service.)
  clusterDNS: []
"#,
        );
    }
    yaml.push_str("\n# Frozen databases. An infrastructure binding overrides the corresponding database.\npostgres: ");
    yaml.push_str(
        &serde_json::to_string(&analysis.postgres)
            .into_alien_error()
            .context(ErrorData::JsonSerializationFailed {
                reason: "serializing Postgres chart defaults".into(),
            })?,
    );
    yaml.push('\n');
    Ok(yaml)
}

fn append_stack_settings(yaml: &mut String, stack_settings: &StackSettings) -> Result<()> {
    if stack_settings == &StackSettings::default() {
        yaml.push_str("\nstackSettings: null\n");
        return Ok(());
    }

    // JSON is valid YAML and quotes strings such as "off" that Helm
    // otherwise interprets as booleans under YAML 1.1.
    let serialized = serde_json::to_string_pretty(stack_settings)
        .into_alien_error()
        .context(ErrorData::JsonSerializationFailed {
            reason: "failed to serialize stack settings into chart values".to_string(),
        })?;

    if serialized == "{}" || serialized.is_empty() {
        yaml.push_str("\nstackSettings: null\n");
        return Ok(());
    }

    yaml.push_str("\nstackSettings:\n");
    for line in serialized.lines() {
        yaml.push_str("  ");
        yaml.push_str(line);
        yaml.push('\n');
    }

    Ok(())
}

fn append_service_accounts(yaml: &mut String, analysis: &ChartAnalysis) {
    yaml.push_str("serviceAccounts:\n");
    if analysis.service_accounts.is_empty() {
        yaml.push_str("  {}\n");
    } else {
        for name in &analysis.service_accounts {
            yaml.push_str(&format!(
                "  {}:\n    annotations: {{}}\n    labels: {{}}\n",
                yaml_key(name)
            ));
            append_service_account_rbac(yaml, analysis.service_account_rbac.get(name));
        }
    }
}

/// The `infrastructure` values for Frozen resources the setup already created: a Storage bucket
/// in the registered state is bound by its real name, the same binding the Terraform module's
/// `chart_infrastructure_json` carries. A resource with no created bucket is left out, so the
/// preflight names it and the Helm value to set.
fn append_registered_infrastructure(
    yaml: &mut String,
    stack: &Stack,
    stack_state: &alien_core::StackState,
    base_platform: Option<Platform>,
) {
    let service = match base_platform {
        Some(Platform::Aws) => "s3",
        Some(Platform::Gcp) => "gcs",
        _ => {
            yaml.push_str("infrastructure: null\n");
            return;
        }
    };
    let mut entries = String::new();
    for (resource_id, entry) in stack.resources() {
        if entry.lifecycle != ResourceLifecycle::Frozen
            || entry.config.downcast_ref::<alien_core::Storage>().is_none()
        {
            continue;
        }
        let Some(bucket) = stack_state
            .resources
            .get(resource_id)
            .and_then(|state| state.outputs.as_ref())
            .and_then(|outputs| outputs.downcast_ref::<alien_core::StorageOutputs>())
            .map(|outputs| outputs.bucket_name.as_str())
            .filter(|bucket| !bucket.is_empty())
        else {
            continue;
        };
        entries.push_str(&format!(
            "  {}:\n    type: storage\n    service: {service}\n    bucketName: {}\n",
            yaml_key(resource_id),
            yaml_string(bucket)
        ));
    }
    if entries.is_empty() {
        yaml.push_str("infrastructure: null\n");
    } else {
        yaml.push_str("infrastructure:\n");
        yaml.push_str(&entries);
    }
}

fn append_registered_service_accounts(
    yaml: &mut String,
    analysis: &ChartAnalysis,
    stack_state: &alien_core::StackState,
    base_platform: Option<Platform>,
) {
    yaml.push_str("serviceAccounts:\n");
    if analysis.service_accounts.is_empty() {
        yaml.push_str("  {}\n");
        return;
    }

    for name in &analysis.service_accounts {
        yaml.push_str(&format!("  {}:\n", yaml_key(name)));
        match base_platform.and_then(|base| {
            service_account_identity_for_profile(stack_state, name).map(|identity| (base, identity))
        }) {
            Some((base_platform, identity)) => {
                yaml.push_str("    annotations:\n");
                yaml.push_str(&format!(
                    "      {}: {}\n",
                    yaml_key(identity_annotation_key(Some(base_platform))),
                    yaml_string(identity)
                ));
            }
            None => yaml.push_str("    annotations: {}\n"),
        }
        yaml.push_str("    labels: {}\n");
        append_service_account_rbac(yaml, analysis.service_account_rbac.get(name));
    }
}

fn append_service_account_rbac(yaml: &mut String, rules: Option<&Vec<KubernetesRoleRule>>) {
    let Some(rules) = rules.filter(|rules| !rules.is_empty()) else {
        return;
    };

    yaml.push_str("    rbac:\n");
    yaml.push_str("      rules:\n");
    for rule in rules {
        yaml.push_str("        - apiGroups: ");
        append_yaml_inline_string_list(yaml, &rule.api_groups);
        yaml.push('\n');
        yaml.push_str("          resources: ");
        append_yaml_inline_string_list(yaml, &rule.resources);
        yaml.push('\n');
        yaml.push_str("          verbs: ");
        append_yaml_inline_string_list(yaml, &rule.verbs);
        yaml.push('\n');
    }
}

fn append_yaml_inline_string_list(yaml: &mut String, values: &[&str]) {
    yaml.push('[');
    for (idx, value) in values.iter().enumerate() {
        if idx > 0 {
            yaml.push_str(", ");
        }
        yaml.push_str(&yaml_string(value));
    }
    yaml.push(']');
}

fn append_manager_service_account(
    yaml: &mut String,
    stack_state: &alien_core::StackState,
    base_platform: Option<Platform>,
) -> Result<()> {
    yaml.push_str("managerServiceAccount:\n");
    match remote_stack_management_identity(stack_state, base_platform)? {
        Some(identity) => {
            yaml.push_str("  annotations:\n");
            yaml.push_str(&format!(
                "    {}: {}\n",
                yaml_key(identity_annotation_key(base_platform)),
                yaml_string(&identity)
            ));
        }
        None => yaml.push_str("  annotations: {}\n"),
    }
    if base_platform == Some(Platform::Azure) {
        yaml.push_str("  labels:\n");
        yaml.push_str("    azure.workload.identity/use: 'true'\n");
    } else {
        yaml.push_str("  labels: {}\n");
    }
    Ok(())
}

fn append_runtime_cloud_identity(yaml: &mut String, base_platform: Option<Platform>) {
    if base_platform != Some(Platform::Azure) {
        return;
    }

    yaml.push_str("runtime:\n");
    yaml.push_str("  podLabels:\n");
    yaml.push_str("    azure.workload.identity/use: 'true'\n");
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AzureBasePlatformConfig {
    subscription_id: String,
    tenant_id: Option<String>,
}

fn azure_base_platform_config(
    stack_state: &alien_core::StackState,
    base_platform: Option<Platform>,
) -> Result<Option<AzureBasePlatformConfig>> {
    if base_platform != Some(Platform::Azure) {
        return Ok(None);
    }

    let subscription_id = stack_state
        .resources
        .values()
        .find_map(|resource| {
            resource
                .outputs
                .as_ref()
                .and_then(|outputs| outputs.downcast_ref::<RemoteStackManagementOutputs>())
                .and_then(|outputs| {
                    azure_subscription_id_from_resource_id(&outputs.management_resource_id)
                })
        })
        .or_else(|| {
            stack_state.resources.values().find_map(|resource| {
                resource
                    .outputs
                    .as_ref()
                    .and_then(|outputs| outputs.downcast_ref::<AzureResourceGroupOutputs>())
                    .and_then(|outputs| {
                        azure_subscription_id_from_resource_id(&outputs.resource_id)
                    })
            })
        });

    let tenant_id = azure_remote_stack_management_access_config(stack_state)?
        .and_then(|access_config| access_config.tenant_id);

    Ok(
        subscription_id.map(|subscription_id| AzureBasePlatformConfig {
            subscription_id,
            tenant_id,
        }),
    )
}

fn azure_subscription_id_from_resource_id(resource_id: &str) -> Option<String> {
    let mut parts = resource_id.split('/').filter(|part| !part.is_empty());
    while let Some(part) = parts.next() {
        if part.eq_ignore_ascii_case("subscriptions") {
            return parts.next().map(str::to_string);
        }
    }
    None
}

fn append_cluster_bootstrap(
    yaml: &mut String,
    stack: &Stack,
    stack_state: &alien_core::StackState,
    base_platform: Option<Platform>,
) {
    let eks_managed =
        base_platform == Some(Platform::Aws) && managed_eks_cluster_present(stack, stack_state);

    yaml.push_str("clusterBootstrap:\n");
    yaml.push_str("  metricsServer:\n");
    yaml.push_str(&format!("    enabled: {}\n", eks_managed));
    yaml.push_str("    image: registry.k8s.io/metrics-server/metrics-server:v0.8.1\n");
    yaml.push_str("  storageClass:\n");
    yaml.push_str("    default:\n");
    yaml.push_str(&format!("      enabled: {}\n", eks_managed));
    yaml.push_str("      name: \"gp3\"\n");
    yaml.push_str("      provisioner: \"ebs.csi.eks.amazonaws.com\"\n");
    yaml.push_str("      parameters:\n");
    yaml.push_str("        type: \"gp3\"\n");
    yaml.push_str("        fsType: \"ext4\"\n");
    yaml.push_str("        encrypted: \"true\"\n");
    yaml.push_str("  ingress:\n");
    yaml.push_str("    eksAutoMode:\n");
    yaml.push_str(&format!("      enabled: {}\n", eks_managed));
    yaml.push_str("      name: alb\n");
    yaml.push_str("      controller: eks.amazonaws.com/alb\n");
    yaml.push_str("      scheme: internet-facing\n");
    yaml.push_str("      subnetIds: []\n");
    yaml.push_str("    azureApplicationGatewayForContainers:\n");
    match azure_application_gateway_for_containers_bootstrap(stack_state) {
        Some(bootstrap) => {
            yaml.push_str("      enabled: true\n");
            yaml.push_str("      applicationLoadBalancer:\n");
            yaml.push_str(&format!(
                "        name: {}\n",
                yaml_string(&bootstrap.alb_name)
            ));
            yaml.push_str(&format!(
                "        namespace: {}\n",
                yaml_string(&bootstrap.alb_namespace)
            ));
            yaml.push_str(&format!(
                "        associationSubnetId: {}\n",
                yaml_string(&bootstrap.association_subnet_id)
            ));
        }
        None => {
            yaml.push_str("      enabled: false\n");
            yaml.push_str("      applicationLoadBalancer:\n");
            yaml.push_str("        name: \"\"\n");
            yaml.push_str("        namespace: \"\"\n");
            yaml.push_str("        associationSubnetId: \"\"\n");
        }
    }
    yaml.push_str("  compute:\n");
    yaml.push_str("    eksAutoMode:\n");
    yaml.push_str("      arm64NodePool:\n");
    yaml.push_str(&format!("        enabled: {}\n", eks_managed));
    yaml.push_str("        name: general-purpose-arm64\n");
    yaml.push_str("        nodeClassName: default\n");
    yaml.push_str("        capacityType: on-demand\n");
    yaml.push_str("        instanceCategories:\n");
    yaml.push_str("          - c\n");
    yaml.push_str("          - m\n");
    yaml.push_str("          - r\n");
    yaml.push_str("        minInstanceGeneration: \"5\"\n");
    yaml.push_str("        limits:\n");
    yaml.push_str("          cpu: \"1000\"\n");
    yaml.push_str("          memory: 1000Gi\n");
}

fn managed_eks_cluster_present(stack: &Stack, stack_state: &alien_core::StackState) -> bool {
    stack_state.resources.values().any(|resource| {
        resource
            .outputs
            .as_ref()
            .and_then(|outputs| outputs.downcast_ref::<KubernetesClusterOutputs>())
            .is_some_and(is_managed_eks_cluster_outputs)
            || resource
                .config
                .downcast_ref::<KubernetesCluster>()
                .is_some_and(is_managed_eks_cluster_config)
    }) || stack.resources().any(|(_, entry)| {
        entry
            .config
            .downcast_ref::<KubernetesCluster>()
            .is_some_and(is_managed_eks_cluster_config)
    })
}

fn is_managed_eks_cluster_outputs(outputs: &KubernetesClusterOutputs) -> bool {
    outputs.provider == KubernetesClusterProvider::Eks
        && outputs.ownership == KubernetesClusterOwnership::Managed
}

fn is_managed_eks_cluster_config(cluster: &KubernetesCluster) -> bool {
    cluster.provider == KubernetesClusterProvider::Eks
        && cluster.ownership == KubernetesClusterOwnership::Managed
}

fn azure_application_gateway_for_containers_bootstrap(
    stack_state: &alien_core::StackState,
) -> Option<&alien_core::import::data::AzureApplicationGatewayForContainersBootstrap> {
    stack_state.resources.values().find_map(|resource| {
        resource
            .outputs
            .as_ref()
            .and_then(|outputs| outputs.downcast_ref::<alien_core::KubernetesClusterOutputs>())
            .and_then(|outputs| outputs.azure_application_gateway_for_containers.as_ref())
    })
}

fn service_account_identity_for_profile<'a>(
    stack_state: &'a alien_core::StackState,
    profile: &str,
) -> Option<&'a str> {
    stack_state
        .resources
        .iter()
        .find_map(|(resource_id, resource)| {
            let outputs = resource
                .outputs
                .as_ref()
                .and_then(|outputs| outputs.downcast_ref::<ServiceAccountOutputs>())?;
            let service_account = resource.config.downcast_ref::<ServiceAccount>()?;
            let account_profile =
                alien_core::permission_profile_from_service_account_id(service_account.id());
            (account_profile == profile || resource_id == profile)
                .then_some(outputs.identity.as_str())
        })
}

fn remote_stack_management_identity(
    stack_state: &alien_core::StackState,
    base_platform: Option<Platform>,
) -> Result<Option<String>> {
    let Some(outputs) = stack_state.resources.values().find_map(|resource| {
        resource
            .outputs
            .as_ref()
            .and_then(|outputs| outputs.downcast_ref::<RemoteStackManagementOutputs>())
    }) else {
        return Ok(None);
    };

    if base_platform == Some(Platform::Azure) {
        let Some(access_config) = azure_remote_stack_management_access_config(stack_state)? else {
            return Ok(None);
        };
        return Ok(Some(access_config.uami_client_id));
    }

    Ok(Some(outputs.management_resource_id.clone()))
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AzureRemoteStackManagementAccessConfig {
    uami_client_id: String,
    tenant_id: Option<String>,
}

fn azure_remote_stack_management_access_config(
    stack_state: &alien_core::StackState,
) -> Result<Option<AzureRemoteStackManagementAccessConfig>> {
    let Some(outputs) = stack_state.resources.values().find_map(|resource| {
        resource
            .outputs
            .as_ref()
            .and_then(|outputs| outputs.downcast_ref::<RemoteStackManagementOutputs>())
    }) else {
        return Ok(None);
    };

    let access_config: AzureRemoteStackManagementAccessConfig =
        serde_json::from_str(&outputs.access_configuration)
            .into_alien_error()
            .context(ErrorData::GenericError {
                message: "Failed to parse Azure management access configuration".to_string(),
            })?;

    if access_config.uami_client_id.is_empty() {
        return Err(AlienError::new(ErrorData::GenericError {
            message: "Azure management access configuration is missing uamiClientId".to_string(),
        }));
    }

    Ok(Some(access_config))
}

fn identity_annotation_key(base_platform: Option<Platform>) -> &'static str {
    match base_platform {
        Some(Platform::Gcp) => "iam.gke.io/gcp-service-account",
        Some(Platform::Azure) => "azure.workload.identity/client-id",
        _ => "eks.amazonaws.com/role-arn",
    }
}

fn updates_mode_value(mode: alien_core::UpdatesMode) -> &'static str {
    match mode {
        alien_core::UpdatesMode::Auto => "auto",
        alien_core::UpdatesMode::ApprovalRequired => "approval-required",
    }
}

fn telemetry_mode_value(mode: alien_core::TelemetryMode) -> &'static str {
    match mode {
        alien_core::TelemetryMode::Off => "off",
        alien_core::TelemetryMode::Auto => "auto",
        alien_core::TelemetryMode::ApprovalRequired => "approval-required",
    }
}

fn heartbeats_mode_value(mode: alien_core::HeartbeatsMode) -> &'static str {
    match mode {
        alien_core::HeartbeatsMode::Off => "off",
        alien_core::HeartbeatsMode::On => "on",
    }
}

fn append_infrastructure(yaml: &mut String, analysis: &ChartAnalysis) {
    yaml.push_str("infrastructure:\n");
    if analysis.infrastructure.is_empty() {
        yaml.push_str("  {}\n");
    } else {
        for resource in &analysis.infrastructure {
            yaml.push_str(&format!(
                "  {}:\n    type: {}\n    service: {}\n",
                yaml_key(&resource.id),
                resource.binding_type,
                resource.service
            ));
            for (key, value) in &resource.fields {
                let value = if value == "null" {
                    "null".to_string()
                } else {
                    yaml_string(value)
                };
                yaml.push_str(&format!("    {key}: {value}\n"));
            }
        }
    }
}

fn append_services(yaml: &mut String, analysis: &ChartAnalysis) {
    yaml.push_str("\nservices:\n");
    if analysis.services.is_empty() {
        yaml.push_str("  {}\n");
    } else {
        for service in &analysis.services {
            yaml.push_str(&format!(
                "  {}:\n    type: clusterIp\n    port: 80\n    targetPort: {}\n    component: {}\n",
                yaml_key(&service.id),
                service.target_port,
                yaml_string(&service.component)
            ));
        }
    }
}

fn values_schema_json(stack: &Stack) -> Result<String> {
    let schema = values_schema_with_inputs_json(stack)?;
    let has_sandbox = stack
        .resources()
        .any(|(_, entry)| entry.config.downcast_ref::<alien_core::Sandbox>().is_some());
    if !has_sandbox {
        // A container with egress runs the network probe, whose image an air-gapped
        // install sets through `sandbox.cniProbeImage`; that is the only sandbox value.
        let probe = stack.resources().any(|(_, entry)| {
            entry
                .config
                .downcast_ref::<Container>()
                .is_some_and(|container| container.egress.is_some())
        });
        if !probe {
            return Ok(schema);
        }
        let mut schema: serde_json::Value = serde_json::from_str(&schema)
            .into_alien_error()
            .context(ErrorData::JsonSerializationFailed {
                reason: "failed to parse built-in Helm values schema".to_string(),
            })?;
        schema["properties"]["sandbox"] = serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "cniProbeImage": { "type": "string" } }
        });
        return serde_json::to_string_pretty(&schema)
            .into_alien_error()
            .context(ErrorData::JsonSerializationFailed {
                reason: "failed to serialize Helm values schema".to_string(),
            });
    }
    let mut schema: serde_json::Value = serde_json::from_str(&schema).into_alien_error().context(
        ErrorData::JsonSerializationFailed {
            reason: "failed to parse built-in Helm values schema".to_string(),
        },
    )?;
    schema["properties"]["sandbox"] = serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "runtimeClassName": { "type": "string" },
            "namespace": {
                "type": "string",
                "pattern": "^([a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?)?$"
            },
            "nodeSelector": { "type": "object", "additionalProperties": { "type": "string" } },
            "tolerations": { "type": "array" },
            "warmPoolSize": { "type": "integer", "minimum": 0 },
            "cniProbeImage": { "type": "string" },
            "readClusterDNS": { "enum": ["auto", true, false] },
            "clusterDNS": {
                "type": "array",
                "items": { "type": "string", "pattern": "^([0-9]{1,3}\\.){3}[0-9]{1,3}$" }
            }
        }
    });
    serde_json::to_string_pretty(&schema)
        .into_alien_error()
        .context(ErrorData::JsonSerializationFailed {
            reason: "failed to serialize Helm values schema".to_string(),
        })
}

fn values_schema_with_inputs_json(stack: &Stack) -> Result<String> {
    let base = r##"{
  "$schema": "https://json-schema.org/draft-07/schema#",
  "type": "object",
  "additionalProperties": false,
  "properties": {
    "nameOverride": { "type": "string" },
    "fullnameOverride": { "type": "string" },
    "inputValues": {
      "type": "object",
      "additionalProperties": {
        "anyOf": [
          { "type": "string" },
          { "type": "number" },
          { "type": "boolean" },
          { "type": "array", "items": { "type": "string" } }
        ]
      }
    },
    "management": {
      "type": "object",
      "additionalProperties": false,
      "required": ["token", "updates", "telemetry", "healthChecks"],
      "properties": {
        "token": { "type": "string" },
        "existingSecret": {
          "type": "object",
          "additionalProperties": false,
          "description": "Accepted for upgrades from an earlier chart only: the Secret that holds the management token.",
          "properties": {
            "name": { "type": "string" },
            "tokenKey": { "type": "string", "minLength": 1 }
          }
        },
        "enrollmentCode": { "type": "string" },
        "enrollmentCodeSecret": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "name": { "type": "string" },
            "key": { "type": "string", "minLength": 1 }
          }
        },
        "audience": { "type": "string" },
        "name": { "type": "string" },
        "url": { "type": "string" },
        "defaultUrl": { "type": "string" },
        "deploymentId": { "type": ["string", "null"] },
        "setupItem": { "type": "string" },
        "updates": { "type": "string", "enum": ["auto", "approval-required"] },
        "telemetry": { "type": "string", "enum": ["auto", "approval-required", "off"] },
        "healthChecks": { "type": "string", "enum": ["on", "off"] }
      },
      "if": {
        "required": ["enrollmentCode"],
        "properties": { "enrollmentCode": { "minLength": 1 } }
      },
      "then": {
        "required": ["audience", "deploymentId"],
        "properties": {
          "audience": { "minLength": 1 },
          "deploymentId": { "type": "string", "minLength": 1 },
          "token": { "enum": [""] },
          "enrollmentCodeSecret": { "properties": { "name": { "enum": [""] } } }
        }
      },
      "allOf": [{
        "if": {
          "required": ["enrollmentCodeSecret"],
          "properties": { "enrollmentCodeSecret": { "required": ["name"], "properties": { "name": { "minLength": 1 } } } }
        },
        "then": {
          "required": ["audience", "deploymentId"],
          "properties": {
            "audience": { "minLength": 1 },
            "deploymentId": { "type": "string", "minLength": 1 },
            "token": { "enum": [""] }
          }
        }
      }]
    },
    "global": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "imageRegistry": {
          "type": "string",
          "description": "Site registry (host[/path]) every image is pulled from: the Operator, its hooks and probes, the log collector and the application's workloads. Images keep their repository path, tag and digest."
        }
      }
    },
    "runtime": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "image": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "repository": { "type": "string", "minLength": 1 },
            "tag": { "type": "string", "minLength": 1 },
            "pullPolicy": { "type": "string", "enum": ["Always", "IfNotPresent", "Never"] },
            "digest": { "type": "string", "pattern": "^(sha256:[a-f0-9]{64})?$" },
            "pin": { "type": "boolean" },
            "pullWithManagementToken": { "type": "boolean" },
            "selfUpdate": { "type": "boolean" }
          }
        },
        "imagePullSecrets": {
          "type": "array",
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["name"],
            "properties": { "name": { "type": "string", "minLength": 1 } }
          }
        },
        "workloadRestartPolicy": { "type": "boolean" },
        "podLabels": {
          "type": "object",
          "propertyNames": { "not": { "enum": ["app.kubernetes.io/name", "app.kubernetes.io/instance", "alien.dev/log-collector-exclude"] } },
          "additionalProperties": { "type": "string" }
        },
        "podAnnotations": { "type": "object", "additionalProperties": { "type": "string" } },
        "automountServiceAccountToken": { "type": "boolean" },
        "encryption": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "key": { "type": "string", "pattern": "^$|^[a-fA-F0-9]{64}$" },
            "existingSecret": {
              "type": "object",
              "additionalProperties": false,
              "description": "Accepted for upgrades from an earlier chart only: the Secret that holds the encryption key.",
              "properties": {
                "name": { "type": "string" },
                "key": { "type": "string", "minLength": 1 }
              }
            }
          }
        },
        "replicas": { "type": "integer", "minimum": 1, "maximum": 1 },
        "resources": { "type": "object" },
        "api": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "enabled": { "type": "boolean" },
            "bindHost": { "type": "string" },
            "port": { "type": "integer", "minimum": 1, "maximum": 65535 },
            "service": {
              "type": "object",
              "additionalProperties": false,
              "properties": {
                "type": { "type": "string", "enum": ["ClusterIP", "NodePort", "LoadBalancer"] }
              }
            }
          }
        },
        "probes": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "liveness": { "$ref": "#/definitions/httpProbe" },
            "readiness": { "$ref": "#/definitions/httpProbe" }
          }
        },
        "security": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "podSecurityContext": { "type": "object" },
            "containerSecurityContext": { "type": "object" }
          }
        },
        "tmp": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "enabled": { "type": "boolean" },
            "sizeLimit": { "type": "string" }
          }
        },
        "data": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "mountPath": { "type": "string", "minLength": 1 },
            "persistence": {
              "type": "object",
              "additionalProperties": false,
              "properties": {
                "enabled": { "type": "boolean" },
                "existingClaim": { "type": "string" },
                "storageClassName": { "type": "string" },
                "storageClassCheck": { "type": "boolean" },
                "accessModes": { "type": "array", "items": { "type": "string" } },
                "size": { "type": "string" }
              }
            }
          }
        },
        "scheduling": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "nodeSelector": { "type": "object", "additionalProperties": { "type": "string" } },
            "tolerations": { "type": "array" },
            "affinity": { "type": "object" },
            "topologySpreadConstraints": { "type": "array" },
            "priorityClassName": { "type": "string" },
            "runtimeClassName": { "type": "string" }
          }
        },
        "workloadPriority": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "create": { "type": "boolean" },
            "classes": {
              "type": "object",
              "additionalProperties": false,
              "properties": {
                "critical": { "type": "string" },
                "high": { "type": "string" },
                "normal": { "type": "string" },
                "low": { "type": "string" }
              }
            }
          }
        },
        "pdb": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "enabled": { "type": "boolean" },
            "minAvailable": { "type": ["integer", "string"] },
            "maxUnavailable": { "type": ["integer", "string"] }
          }
        },
        "networkPolicy": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "enabled": { "type": "boolean" },
            "mode": { "type": "string", "enum": ["open", "restricted"] },
            "dns": {
              "type": "object",
              "additionalProperties": false,
              "properties": {
                "namespace": { "type": "string" },
                "podLabels": { "type": "object", "additionalProperties": { "type": "string" } },
                "clusterIPs": { "type": "array", "items": { "type": "string" } }
              }
            },
            "ingress": {
              "type": "object",
              "additionalProperties": false,
              "properties": {
                "enabled": { "type": "boolean" },
                "extraRules": { "type": "array", "items": { "type": "object" } }
              }
            },
            "egress": {
              "type": "object",
              "additionalProperties": false,
              "properties": {
                "enabled": { "type": "boolean" },
                "ports": { "type": "array", "items": { "type": "integer" } },
                "extraRules": { "type": "array", "items": { "type": "object" } }
              }
            }
          }
        },
        "cleanup": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "onUninstall": {
              "type": "object",
              "additionalProperties": false,
              "properties": {
                "enabled": { "type": "boolean" },
                "deletePersistentVolumeClaims": { "type": "boolean" },
                "helmHistoryBackend": { "type": "string", "enum": ["secret", "configmap"] },
                "image": {
                  "type": "object",
                  "additionalProperties": false,
                  "properties": {
                    "repository": { "type": "string", "minLength": 1 },
                    "tag": { "type": "string", "minLength": 1 },
                    "digest": { "type": "string", "pattern": "^(sha256:[a-f0-9]{64})?$" },
                    "pullPolicy": { "type": "string", "enum": ["Always", "IfNotPresent", "Never"] }
                  }
                }
              }
            }
          }
        }
      }
    },
    "managerServiceAccount": {
      "type": "object",
      "properties": {
        "annotations": { "type": "object", "additionalProperties": { "type": "string" } },
        "labels": { "type": "object", "additionalProperties": { "type": "string" } }
      }
    },
    "logCollector": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "enabled": { "type": "boolean" },
        "mode": { "type": "string", "enum": ["nodeAgent", "podApi"] },
        "token": { "type": "string", "description": "Accepted for upgrades from an earlier chart only: the collector token that install used." },
        "maxStreams": { "type": "integer", "minimum": 1, "maximum": 256 },
        "imagePullSecrets": {
          "type": "array",
          "description": "Pull secrets for the node collector image. Defaults to runtime.imagePullSecrets.",
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["name"],
            "properties": { "name": { "type": "string", "minLength": 1 } }
          }
        },
        "image": {
          "type": "object",
          "description": "Node collector image; ignored in podApi mode.",
          "additionalProperties": false,
          "properties": {
            "repository": { "type": "string", "minLength": 1 },
            "tag": { "type": "string", "minLength": 1 },
            "digest": { "type": "string", "pattern": "^(sha256:[a-f0-9]{64})?$" },
            "pullPolicy": { "type": "string", "enum": ["Always", "IfNotPresent", "Never"] }
          }
        },
        "resources": { "type": "object", "description": "Node collector resources; ignored in podApi mode." },
        "scope": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "deploymentLabelKey": {
              "type": "string",
              "minLength": 1,
              "maxLength": 264,
              "pattern": "^[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?)*/deployment$"
            },
            "legacyDeploymentLabelKey": {
              "type": "string",
              "maxLength": 264,
              "pattern": "^$|^[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?)*/deployment$"
            },
            "deploymentLabelValue": { "type": "string" },
            "podLabelKey": {
              "type": "string",
              "maxLength": 317,
              "pattern": "^$|^([a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?)*/)?[A-Za-z0-9]([-A-Za-z0-9_.]{0,61}[A-Za-z0-9])?$"
            },
            "podLabelValue": {
              "type": "string",
              "maxLength": 63,
              "pattern": "^$|^[A-Za-z0-9]([-A-Za-z0-9_.]{0,61}[A-Za-z0-9])?$"
            }
          }
        }
      }
    },
    "serviceAccounts": {
      "type": "object",
      "additionalProperties": {
        "type": "object",
        "properties": {
          "annotations": { "type": "object", "additionalProperties": { "type": "string" } },
          "labels": { "type": "object", "additionalProperties": { "type": "string" } },
          "rbac": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
              "rules": {
                "type": "array",
                "items": {
                  "type": "object",
                  "additionalProperties": false,
                  "properties": {
                    "apiGroups": {
                      "type": "array",
                      "items": { "type": "string" }
                    },
                    "resources": {
                      "type": "array",
                      "items": { "type": "string", "minLength": 1 }
                    },
                    "verbs": {
                      "type": "array",
                      "items": { "type": "string", "minLength": 1 }
                    }
                  },
                  "required": ["apiGroups", "resources", "verbs"]
                }
              }
            }
          }
        }
      }
    },
    "stackSettings": {
      "type": ["object", "null"],
      "properties": {
        "deploymentModel": { "type": "string", "enum": ["pull", "Pull"] },
        "updates": { "type": "string" },
        "telemetry": { "type": "string" },
        "heartbeats": { "type": "string" },
        "quotaWarningOverrides": { "type": "array", "items": { "type": "string" } },
        "network": { "type": ["object", "null"] },
        "domains": { "type": ["object", "null"] },
        "compute": { "type": ["object", "null"] },
        "publicEndpoints": { "type": ["object", "null"] },
        "kubernetes": {
          "type": ["object", "null"],
          "properties": {
            "cluster": {
              "type": ["object", "null"],
              "properties": {
                "ownership": { "type": "string" },
                "namespace": { "type": ["string", "null"] },
                "cloud": { "type": ["object", "null"] }
              }
            },
            "exposure": {
              "type": ["object", "null"],
              "required": ["mode"],
              "properties": {
                "mode": { "type": "string", "enum": ["disabled", "generated", "custom", "customBaseDomain"] },
                "domain": { "type": "string" },
                "baseDomain": { "type": "string" },
                "route": { "type": "object" },
                "certificate": { "type": "object" }
              }
            }
          },
          "additionalProperties": false
        }
      },
      "additionalProperties": true
    },
    "postgres": {
      "type": "object",
      "description": "One entry per Postgres resource in the stack, keyed by resource ID.",
      "additionalProperties": {
        "type": "object",
        "additionalProperties": false,
        "properties": {
          "enabled": { "type": "boolean", "description": "Run this database in the cluster as a StatefulSet. Off by default: supply an infrastructure binding instead." },
          "existingPasswordSecret": { "type": "string", "description": "Secret you manage, with a `password` key, used instead of the password the Operator creates for this database." },
          "recordedImage": { "type": "string", "description": "The retained PVC's alien.dev/postgres-image annotation. Defaults to the shipped image; set it when the retained volume runs another image and the chart is rendered without cluster access." },
          "image": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
              "repository": { "type": "string", "minLength": 1 },
              "tag": { "type": "string", "minLength": 1 }
            }
          },
          "storage": { "type": "string", "minLength": 1 },
          "storageClassName": { "type": "string" },
          "highAvailability": { "type": "boolean" },
          "encryptionKey": { "type": ["object", "string", "null"] },
          "resources": { "type": "object" }
        }
      }
    },
    "infrastructure": { "type": ["object", "null"] },
    "infrastructureExistingSecret": { "type": "string" },
    "rbac": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "routing": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "enabled": { "type": "boolean", "description": "Grant the Operator Role the rules for Ingresses, Gateways, HTTPRoutes and load balancer health checks." }
          }
        }
      }
    },
    "gitops": {
      "type": "object",
      "description": "Accepted for upgrades from an earlier chart only. It has no effect.",
      "additionalProperties": false,
      "properties": { "enabled": { "type": "boolean" } }
    },
    "basePlatform": { "type": ["string", "null"], "enum": ["aws", "gcp", "azure", null] },
    "basePlatformConfig": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "gcp": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "projectId": { "type": "string" },
            "region": { "type": "string" }
          }
        },
        "aws": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "region": { "type": "string" }
          }
        },
        "azure": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "location": { "type": "string" },
            "subscriptionId": { "type": "string" },
            "tenantId": { "type": "string" }
          }
        }
      }
    },
    "airgapped": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "enabled": { "type": "boolean" },
        "bundleSigningKey": { "type": "string" },
        "bundleKeys": {
          "type": "array",
          "items": {
            "type": "object",
            "required": ["payload", "signatures"],
            "properties": {
              "payload": { "type": "string" },
              "signatures": { "type": "array", "items": { "type": "object" } }
            }
          }
        }
      }
    },
    "tunnel": {
      "type": "object",
      "description": "Deprecated and ignored: container tunnels were removed. Kept so upgrades of installs that saved tunnel.enabled still pass validation.",
      "additionalProperties": false,
      "properties": {
        "enabled": { "type": "boolean" }
      }
    },
    "heartbeat": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "collection": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "nodes": {
              "type": "object",
              "additionalProperties": false,
              "properties": {
                "enabled": { "type": "boolean" }
              }
            }
          }
        }
      }
    },
    "clusterBootstrap": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "metricsServer": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "enabled": { "type": "boolean" },
            "image": { "type": "string" }
          }
        },
        "storageClass": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "default": {
              "type": "object",
              "additionalProperties": false,
              "properties": {
                "enabled": { "type": "boolean" },
                "name": { "type": "string" },
                "provisioner": { "type": "string" },
                "parameters": { "type": "object", "additionalProperties": { "type": "string" } }
              }
            }
          }
        },
        "ingress": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "eksAutoMode": {
              "type": "object",
              "additionalProperties": false,
              "properties": {
                "enabled": { "type": "boolean" },
                "name": { "type": "string" },
                "controller": { "type": "string" },
                "scheme": { "type": "string" },
                "subnetIds": {
                  "type": "array",
                  "items": { "type": "string" }
                }
              }
            },
            "azureApplicationGatewayForContainers": {
              "type": "object",
              "additionalProperties": false,
              "properties": {
                "enabled": { "type": "boolean" },
                "applicationLoadBalancer": {
                  "type": "object",
                  "additionalProperties": false,
                  "properties": {
                    "name": { "type": "string" },
                    "namespace": { "type": "string" },
                    "associationSubnetId": { "type": "string" }
                  }
                }
              }
            }
          }
        },
        "compute": {
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "eksAutoMode": {
              "type": "object",
              "additionalProperties": false,
              "properties": {
                "arm64NodePool": {
                  "type": "object",
                  "additionalProperties": false,
                  "properties": {
                    "enabled": { "type": "boolean" },
                    "name": { "type": "string" },
                    "nodeClassName": { "type": "string" },
                    "capacityType": { "type": "string" },
                    "instanceCategories": {
                      "type": "array",
                      "items": { "type": "string" }
                    },
                    "minInstanceGeneration": { "type": "string" },
                    "limits": {
                      "type": "object",
                      "additionalProperties": false,
                      "properties": {
                        "cpu": { "type": "string" },
                        "memory": { "type": "string" }
                      }
                    }
                  }
                }
              }
            }
          }
        }
      }
    },
    "serviceAccountPrefix": {
      "type": "string",
      "maxLength": 63,
      "pattern": "^$|^[A-Za-z0-9]([-A-Za-z0-9_.]*[A-Za-z0-9])?$"
    },
    "services": {
      "type": "object",
      "additionalProperties": {
        "type": "object",
        "additionalProperties": false,
        "properties": {
          "type": { "type": "string", "enum": ["clusterIp", "loadBalancer"] },
          "port": { "type": "integer", "minimum": 1, "maximum": 65535 },
          "targetPort": { "type": "integer", "minimum": 1, "maximum": 65535 },
          "component": { "type": "string" }
        }
      }
    },
    "publicEndpoints": {
      "type": "object",
      "additionalProperties": {
        "type": "object",
        "additionalProperties": { "type": "string" }
      }
    },
    "persistentStorage": { "type": "object" },
    "ephemeralStorage": { "type": "object" }
  },
  "definitions": {
    "httpProbe": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "enabled": { "type": "boolean" },
        "path": { "type": "string", "minLength": 1 },
        "initialDelaySeconds": { "type": "integer", "minimum": 0 },
        "periodSeconds": { "type": "integer", "minimum": 1 },
        "timeoutSeconds": { "type": "integer", "minimum": 1 },
        "failureThreshold": { "type": "integer", "minimum": 1 }
      }
    }
  },
  "oneOf": [
    {
      "title": "registered setup",
      "required": ["management"],
      "properties": {
        "management": {
          "required": ["token", "deploymentId"],
          "properties": {
            "deploymentId": { "type": "string", "minLength": 1 }
          }
        },
        "infrastructure": { "type": ["object", "null"] }
      }
    },
    {
      "title": "initialize path",
      "required": ["management"],
      "properties": {
        "management": {
          "properties": {
            "deploymentId": { "type": "null" }
          }
        },
        "stackSettings": { "type": ["object", "null"] },
        "infrastructure": { "type": ["object", "null"] }
      }
    }
  ]
}
"##;

    // Deployer secrets are Kubernetes Secrets the deployer creates in the
    // namespace; with `additionalProperties: false`, a value for one in Helm
    // values is refused.
    let deployer_inputs = stack
        .inputs()
        .iter()
        .filter(|input| {
            (input
                .provided_by
                .contains(&alien_core::StackInputProvider::Deployer)
                || input.controls_input(stack.inputs(), |dependent| {
                    dependent
                        .provided_by
                        .contains(&alien_core::StackInputProvider::Deployer)
                        && dependent.applies_to(Platform::Kubernetes)
                }))
                && !is_deployer_secret_input(input)
        })
        .collect::<Vec<_>>();
    if deployer_inputs.is_empty() && !stack.inputs().iter().any(is_deployer_secret_input) {
        return Ok(base.to_string());
    }

    let mut schema: serde_json::Value = serde_json::from_str(base).into_alien_error().context(
        ErrorData::JsonSerializationFailed {
            reason: "failed to parse built-in Helm values schema".to_string(),
        },
    )?;
    let input_schema = &mut schema["properties"]["inputValues"];
    input_schema["additionalProperties"] = serde_json::Value::Bool(false);
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    let mut conditional = Vec::new();
    for input in deployer_inputs {
        if stack.inputs().iter().any(|input| input.when.is_some())
            && !input.applies_to(Platform::Kubernetes)
        {
            properties.insert(input.id.clone(), serde_json::json!({}));
            continue;
        }
        if input.required && input.default.is_none() && input.when.is_none() {
            required.push(input.id.clone());
        }
        use alien_core::StackInputKind;
        let kind = match input.kind {
            StackInputKind::String | StackInputKind::Secret | StackInputKind::Enum => "string",
            StackInputKind::Number => "number",
            StackInputKind::Integer => "integer",
            StackInputKind::Boolean => "boolean",
            StackInputKind::StringList => "array",
        };
        let mut field = serde_json::json!({ "type": kind });
        if matches!(input.kind, StackInputKind::StringList) {
            field["items"] = serde_json::json!({ "type": "string" });
        }
        if let Some(validation) = &input.validation {
            if let Some(min_length) = validation.min_length {
                field["minLength"] = serde_json::json!(min_length);
            }
            if let Some(max_length) = validation.max_length {
                field["maxLength"] = serde_json::json!(max_length);
            }
            if let Some(pattern) = &validation.pattern {
                field["pattern"] = serde_json::json!(pattern);
            }
            if let Some(values) = &validation.values {
                field["enum"] = serde_json::json!(values);
            }
            if let Some(min_items) = validation.min_items {
                field["minItems"] = serde_json::json!(min_items);
            }
            if let Some(max_items) = validation.max_items {
                field["maxItems"] = serde_json::json!(max_items);
            }
            if matches!(input.kind, StackInputKind::Number | StackInputKind::Integer) {
                for (bound, key) in [
                    (validation.min.as_deref(), "minimum"),
                    (validation.max.as_deref(), "maximum"),
                ] {
                    if let Some(bound) = bound {
                        field[key] =
                            serde_json::Value::Number(bound.parse().into_alien_error().context(
                                ErrorData::JsonSerializationFailed {
                                    reason: format!(
                                        "invalid numeric bound for input '{}'",
                                        input.id
                                    ),
                                },
                            )?);
                    }
                }
            }
            if validation.format.as_deref() == Some("url") {
                field["format"] = serde_json::json!("uri");
            }
        }
        if let Some(when) = &input.when {
            let reference = stack
                .inputs()
                .iter()
                .find(|reference| reference.id == when.input);
            let mut condition =
                serde_json::json!({"properties": {&when.input: {"const": when.equals}}});
            if !reference.is_some_and(|reference| reference.applies_to(Platform::Kubernetes)) {
                condition = serde_json::Value::Bool(!when.equals);
            } else if !reference.is_some_and(|reference| matches!(reference.default, Some(alien_core::StackInputDefaultValue::Boolean(value)) if value == when.equals)) {
                condition["required"] = serde_json::json!([&when.input]);
            }
            conditional.push(
                serde_json::json!({"if": condition, "then": {"properties": {&input.id: field}}}),
            );
            properties.insert(input.id.clone(), serde_json::json!({}));
        } else {
            properties.insert(input.id.clone(), field);
        }
    }
    if !conditional.is_empty() {
        input_schema["allOf"] = serde_json::json!(conditional);
    }
    input_schema["properties"] = serde_json::Value::Object(properties);
    if !required.is_empty() {
        // The shipped values.yaml is a reviewable template without credentials
        // or user inputs. Keep it lintable, and require unresolved inputs only
        // on the initialization path with a management credential. A registered
        // deployment already has its inputs. Preserve the base schema's oneOf.
        schema["allOf"] = serde_json::json!([{
            "anyOf": [
                {
                    "required": ["management"],
                    "properties": {
                        "management": {
                            "required": ["token"],
                            "properties": {
                                "token": { "enum": [""] }
                            }
                        }
                    }
                },
                {
                    "required": ["management"],
                    "properties": {
                        "management": {
                            "required": ["deploymentId"],
                            "properties": { "deploymentId": { "type": "string", "minLength": 1 } }
                        }
                    }
                },
                {
                    "required": ["management", "inputValues"],
                    "properties": {
                        "management": {
                            "anyOf": [
                                { "required": ["url"], "properties": { "url": { "minLength": 1 } } },
                                { "required": ["defaultUrl"], "properties": { "defaultUrl": { "minLength": 1 } } }
                            ],
                            "properties": { "deploymentId": { "type": "null" } }
                        },
                        "inputValues": { "required": required }
                    }
                }
            ]
        }]);
    }
    serde_json::to_string_pretty(&schema)
        .into_alien_error()
        .context(ErrorData::JsonSerializationFailed {
            reason: "failed to serialize Helm input values schema".to_string(),
        })
}

fn resolve_template_inputs(template: String, conditional: bool) -> String {
    if !conditional {
        return template;
    }
    template.replace(
        ".Values.inputValues",
        "(include \"deployment.inputValues\" . | fromJson)",
    )
}

fn stack_inputs_tpl(stack: &Stack) -> Result<String> {
    let mut template = String::from(
        r#"{{- define "deployment.inputValues" -}}
{{- $values := deepCopy (default dict .Values.inputValues) -}}
{{- $conditions := deepCopy $values -}}
"#,
    );
    for input in stack.inputs() {
        if !input.applies_to(Platform::Kubernetes) {
            template.push_str(&format!("{{{{- $_ := unset $values {:?} -}}}}\n", input.id));
            template.push_str(&format!(
                "{{{{- $_ := set $conditions {:?} false -}}}}\n",
                input.id
            ));
            continue;
        }
        if let Some(default) = &input.default {
            let value = match default {
                alien_core::StackInputDefaultValue::String(value) => serde_json::json!(value),
                alien_core::StackInputDefaultValue::Number(value) => serde_json::from_str(value)
                    .into_alien_error()
                    .context(ErrorData::JsonSerializationFailed {
                        reason: format!("invalid numeric default for '{}'", input.id),
                    })?,
                alien_core::StackInputDefaultValue::Boolean(value) => serde_json::json!(value),
                alien_core::StackInputDefaultValue::StringList(value) => serde_json::json!(value),
            };
            let json = serde_json::json!([value]).to_string();
            template.push_str(&format!("{{{{- if not (hasKey $conditions {id:?}) -}}}}{{{{- $_ := set $conditions {id:?} (first (fromJsonArray {json:?})) -}}}}{{{{- end -}}}}\n", id=input.id));
        }
    }
    for input in stack.inputs().iter().filter(|input| {
        input.when.is_some()
            && input.applies_to(Platform::Kubernetes)
            && input
                .provided_by
                .contains(&alien_core::StackInputProvider::Deployer)
    }) {
        let Some(when) = &input.when else {
            continue;
        };
        template.push_str(&format!("{{{{- if not (and (hasKey $conditions {reference:?}) (eq (toJson (get $conditions {reference:?})) {expected:?})) -}}}}{{{{- $_ := unset $values {id:?} -}}}}", reference=when.input, expected=when.equals.to_string(), id=input.id));
        if input.required && input.default.is_none() && !is_deployer_secret_input(input) {
            template.push_str(&format!(r#"{{{{- else if and (not .Values.management.deploymentId) (or .Values.management.token (include "deployment.credentialSecretName" .)) (not (hasKey $values {id:?})) -}}}}{{{{- fail {message:?} -}}}}"#, id=input.id, message=format!("Stack input '{}' is required", input.id)));
        }
        template.push_str("{{- end -}}\n");
    }
    for input in stack.inputs().iter().filter(|input| {
        !input
            .provided_by
            .contains(&alien_core::StackInputProvider::Deployer)
    }) {
        template.push_str(&format!("{{{{- $_ := unset $values {:?} -}}}}\n", input.id));
    }
    template.push_str("{{- toJson $values -}}\n{{- end -}}\n");
    Ok(template)
}

fn helpers_tpl() -> String {
    r#"{{- define "deployment.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- /*
Image reference for a repository, tag and optional digest. When global.imageRegistry is set the
registry host is replaced by it (a path after the host is kept as a prefix), so every image the chart
runs comes from the site's mirror. A digest wins over the tag. Keep in step with how the Operator rewrites
workload images to the site registry.
*/ -}}
{{- define "deployment.image" -}}
{{- $repository := .repository -}}
{{- $mirror := trimSuffix "/" (default "" (default dict .root.Values.global).imageRegistry) -}}
{{- if $mirror -}}
{{- $parts := splitList "/" $repository -}}
{{- $first := first $parts -}}
{{- if and (gt (len $parts) 1) (or (contains "." $first) (contains ":" $first) (eq $first "localhost")) -}}
{{- $repository = join "/" (rest $parts) -}}
{{- else if eq (len $parts) 1 -}}
{{- $repository = printf "library/%s" $repository -}}
{{- end -}}
{{- if not (hasPrefix (printf "%s/" $mirror) .repository) -}}
{{- $repository = printf "%s/%s" $mirror $repository -}}
{{- else -}}
{{- $repository = .repository -}}
{{- end -}}
{{- end -}}
{{- if .digest -}}{{ $repository }}@{{ .digest }}{{- else -}}{{ $repository }}:{{ .tag }}{{- end -}}
{{- end -}}
{{- /* The installation's image pull secret names: comma-separated, and as CEL string literals. */ -}}
{{- define "deployment.pullSecretCsv" -}}
{{- $names := list -}}
{{- range .Values.runtime.imagePullSecrets -}}{{- $names = append $names .name -}}{{- end -}}
{{- join "," $names -}}
{{- end -}}
{{- define "deployment.pullSecretNames" -}}
{{- $names := list -}}
{{- range .Values.runtime.imagePullSecrets -}}{{- $names = append $names (printf "'%s'" .name) -}}{{- end -}}
{{- join ", " $names -}}
{{- end -}}
{{- /* An image reference written as one string (repository[:tag][@digest]). */ -}}
{{- define "deployment.mirroredImage" -}}
{{- $image := .image -}}
{{- $digest := "" -}}
{{- $tag := "" -}}
{{- if contains "@" $image -}}
{{- $split := splitList "@" $image -}}
{{- $image = first $split -}}
{{- $digest = last $split -}}
{{- end -}}
{{- $last := last (splitList "/" $image) -}}
{{- if contains ":" $last -}}
{{- $tag = last (splitList ":" $last) -}}
{{- $image = trimSuffix (printf ":%s" $tag) $image -}}
{{- end -}}
{{- $mirror := trimSuffix "/" (default "" (default dict .root.Values.global).imageRegistry) -}}
{{- if not $mirror -}}
{{- .image -}}
{{- else -}}
{{- $ref := include "deployment.image" (dict "root" .root "repository" $image "tag" (default "latest" $tag) "digest" $digest) -}}
{{- $ref -}}
{{- end -}}
{{- end -}}
{{- define "deployment.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}

{{- define "deployment.releaseScopedName" -}}
{{- $suffix := .suffix -}}
{{- $identity := printf "%s/%s" .root.Release.Namespace .root.Release.Name -}}
{{- $hash := sha256sum $identity | trunc 8 -}}
{{- $maxBaseLength := sub 54 (len $suffix) -}}
{{- $rawBase := regexReplaceAll "[^a-z0-9-]" (lower .root.Release.Name) "-" | trimAll "-" -}}
{{- $base := default "release" $rawBase | trunc (int $maxBaseLength) | trimSuffix "-" -}}
{{- printf "%s-%s%s" $base $hash $suffix -}}
{{- end -}}

{{- /* Level -> PriorityClass name for the workloads the Operator creates; "{}" when none is set. */ -}}
{{- define "deployment.priorityClassMap" -}}
{{- $priority := default dict .Values.runtime.workloadPriority -}}
{{- $configured := default dict $priority.classes -}}
{{- $classes := dict -}}
{{- range $level := list "critical" "high" "normal" "low" -}}
{{- $name := default (ternary (include "deployment.releaseScopedName" (dict "root" $ "suffix" (printf "-%s" $level))) "" (default false $priority.create)) (get $configured $level) -}}
{{- if $name -}}
{{- $_ := set $classes $level $name -}}
{{- end -}}
{{- end -}}
{{- toJson $classes -}}
{{- end -}}

{{- define "deployment.logCollectorName" -}}
{{- printf "%s-logs" ((include "deployment.fullname" .) | trunc 58 | trimSuffix "-") -}}
{{- end -}}

{{- define "deployment.logCollectorDaemonSetName" -}}
{{- printf "%s-logs-v2" ((include "deployment.fullname" .) | trunc 55 | trimSuffix "-") -}}
{{- end -}}

{{- define "deployment.labels" -}}
app.kubernetes.io/name: {{ include "deployment.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
{{- end -}}

{{- define "deployment.logCollectorNameLabel" -}}
{{- ternary "node-log-collector" "log-collector" (eq (include "deployment.name" .) "log-collector") -}}
{{- end -}}

{{- define "deployment.logCollectorLabels" -}}
{{- $labels := include "deployment.labels" . | fromYaml -}}
{{- $_ := set $labels "app.kubernetes.io/name" (include "deployment.logCollectorNameLabel" .) -}}
{{- toYaml $labels -}}
{{- end -}}

{{- define "deployment.hookLabels" -}}
app.kubernetes.io/name: {{ ternary "remote-operator-hook" "lifecycle-hook" (eq (include "deployment.name" .) "lifecycle-hook") }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "deployment.managerServiceAccountName" -}}
{{- $prefix := include "deployment.serviceAccountPrefix" . -}}
{{- $raw := printf "%s-manager-sa" $prefix | lower -}}
{{- regexReplaceAll "[^a-z0-9-]" $raw "-" | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "deployment.serviceAccountPrefix" -}}
{{- $source := default (include "deployment.fullname" .) .Values.serviceAccountPrefix -}}
{{- $normalized := regexReplaceAll "-+" (regexReplaceAll "[^a-z0-9-]" (lower $source) "-") "-" | trimAll "-" -}}
{{- if not (regexMatch "^[a-z]" $normalized) -}}
{{- $normalized = printf "r-%s" $normalized -}}
{{- end -}}
{{- if or (ne $source $normalized) (gt (len $normalized) 40) -}}
{{- printf "%s-%s" ($normalized | trunc 31 | trimSuffix "-") (sha256sum $source | trunc 8) -}}
{{- else -}}
{{- $normalized -}}
{{- end -}}
{{- end -}}

{{- /* Keep the immutable cleanup authority when upgrading an existing release. */ -}}
{{- define "deployment.runtimeLabelValue" -}}
{{- if .Values.logCollector.scope.deploymentLabelValue -}}
{{- .Values.logCollector.scope.deploymentLabelValue -}}
{{- else -}}
{{- $scopeName := include "deployment.releaseScopedName" (dict "root" . "suffix" "-runtime-scope") -}}
{{- $existing := lookup "v1" "ConfigMap" .Release.Namespace $scopeName -}}
{{- if $existing -}}
{{- required "The existing runtime cleanup scope has no labelValue." (index (default dict $existing.data) "labelValue") -}}
{{- /* The stack ConfigMap name is stable across chart versions. */ -}}
{{- else if and .Release.IsUpgrade (not (lookup "v1" "ConfigMap" .Release.Namespace (include "deployment.fullname" .))) -}}
{{- fail "Cannot discover the existing runtime cleanup scope. Set logCollector.scope.deploymentLabelValue=<current label> to keep this install's scope when rendering an upgrade without cluster lookup (helm template --is-upgrade or GitOps). Read <current label> from the installed runtime-scope ConfigMap data.labelValue if present; for older charts without that ConfigMap, use the deployment label on the existing runtime workloads." -}}
{{- else -}}
{{- include "deployment.serviceAccountPrefix" . -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "deployment.serviceAccountName" -}}
{{- $prefix := include "deployment.serviceAccountPrefix" .root -}}
{{- $raw := printf "%s-%s-sa" $prefix .name | lower -}}
{{- regexReplaceAll "[^a-z0-9-]" $raw "-" | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "deployment.resourceName" -}}
{{- $raw := .name | lower -}}
{{- $normalized := regexReplaceAll "[^a-z0-9-]" $raw "-" -}}
{{- $collapsed := regexReplaceAll "-+" $normalized "-" | trimAll "-" -}}
{{- default "alien" $collapsed | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- /* Cluster-scoped: the namespace hash keeps installs of the same chart in
different namespaces of one cluster from colliding. */ -}}
{{- define "deployment.heartbeatNodeClusterRoleName" -}}
{{- $suffix := printf "heartbeat-nodes-%s" (sha256sum .Release.Namespace | trunc 8) -}}
{{- printf "%s-%s" (include "deployment.fullname" . | trunc (int (sub 62 (len $suffix))) | trimSuffix "-") $suffix -}}
{{- end -}}
"#
    .to_string()
}

fn serviceaccount_tpl() -> String {
    r#"{{- $runtimeLabelKey := default "alien.dev/deployment" .Values.logCollector.scope.deploymentLabelKey -}}
{{- $runtimeLabelValue := include "deployment.runtimeLabelValue" . -}}
apiVersion: v1
kind: ServiceAccount
metadata:
  name: {{ include "deployment.managerServiceAccountName" . }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
    {{ $runtimeLabelKey }}: {{ $runtimeLabelValue | quote }}
    {{- with .Values.managerServiceAccount.labels }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
  {{- with .Values.managerServiceAccount.annotations }}
  annotations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
---
{{- range $name, $account := .Values.serviceAccounts }}
apiVersion: v1
kind: ServiceAccount
metadata:
  name: {{ include "deployment.serviceAccountName" (dict "root" $ "name" $name) }}
  labels:
    {{- include "deployment.labels" $ | nindent 4 }}
    {{ $runtimeLabelKey }}: {{ $runtimeLabelValue | quote }}
    {{- with $account.labels }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
  {{- with $account.annotations }}
  annotations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
{{- with $.Values.runtime.imagePullSecrets }}
imagePullSecrets:
  {{- toYaml . | nindent 2 }}
{{- end }}
---
{{- end }}
"#
    .to_string()
}

/// The Operator's Role in the release namespace. With release signing the Operator reads
/// ConfigMaps and writes only the install's ledger, so it can't rewrite the signing settings
/// it checks itself against.
fn role_tpl(signing: bool) -> String {
    let core_rules = if signing {
        crate::signing::OPERATOR_CORE_RULES
    } else {
        r#"  - apiGroups: [""]
    resources: ["configmaps", "secrets", "services", "pods", "persistentvolumeclaims"]
    verbs: ["get", "list", "watch", "create", "update", "patch", "delete"]
"#
    };
    format!(
        r#"apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: {{{{ include "deployment.fullname" . }}}}
  labels:
    {{{{- include "deployment.labels" . | nindent 4 }}}}
rules:
{core_rules}{ROLE_RULES}"#
    )
}

const ROLE_RULES: &str = r#"  {{- if and .Values.logCollector.enabled (eq (default "nodeAgent" .Values.logCollector.mode) "podApi") (not (dig "enabled" false (default dict .Values.remoteOperator))) }}
  - apiGroups: [""]
    resources: ["pods/log"]
    verbs: ["get"]
  {{- end }}
  - apiGroups: [""]
    resources: ["serviceaccounts"]
    verbs: ["get"]
  - apiGroups: [""]
    resources: ["events"]
    verbs: ["get", "list", "watch"]
  - apiGroups: ["apps"]
    resources: ["deployments", "statefulsets", "daemonsets", "replicasets"]
    verbs: ["get", "list", "watch", "create", "update", "patch", "delete"]
  - apiGroups: ["metrics.k8s.io"]
    resources: ["pods"]
    verbs: ["get", "list", "watch"]
  - apiGroups: ["batch"]
    resources: ["jobs"]
    verbs: ["get", "list", "watch", "create", "update", "patch", "delete"]
  - apiGroups: ["networking.k8s.io"]
    resources: ["networkpolicies"]
    verbs: ["get", "list", "watch", "create", "update", "patch", "delete"]
  {{- if dig "enabled" true (default dict (dig "routing" dict (default dict .Values.rbac))) }}
  - apiGroups: ["networking.k8s.io"]
    resources: ["ingresses"]
    verbs: ["get", "list", "watch", "create", "update", "patch", "delete"]
  - apiGroups: ["gateway.networking.k8s.io"]
    resources: ["gateways", "httproutes"]
    verbs: ["get", "list", "watch", "create", "update", "patch", "delete"]
  - apiGroups: ["networking.gke.io"]
    resources: ["healthcheckpolicies"]
    verbs: ["get", "list", "watch", "create", "update", "patch", "delete"]
  - apiGroups: ["alb.networking.azure.io"]
    resources: ["healthcheckpolicies"]
    verbs: ["get", "list", "watch", "create", "update", "patch", "delete"]
  {{- end }}
"#;

fn rolebinding_tpl() -> String {
    r#"apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: {{ include "deployment.fullname" . }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
subjects:
  - kind: ServiceAccount
    name: {{ include "deployment.managerServiceAccountName" . }}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: {{ include "deployment.fullname" . }}
---
{{- range $name, $account := .Values.serviceAccounts }}
{{- $rbac := default dict $account.rbac }}
{{- $rules := default list $rbac.rules }}
{{- if $rules }}
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: {{ include "deployment.serviceAccountName" (dict "root" $ "name" $name) }}
  labels:
    {{- include "deployment.labels" $ | nindent 4 }}
rules:
{{- toYaml $rules | nindent 2 }}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: {{ include "deployment.serviceAccountName" (dict "root" $ "name" $name) }}
  labels:
    {{- include "deployment.labels" $ | nindent 4 }}
subjects:
  - kind: ServiceAccount
    name: {{ include "deployment.serviceAccountName" (dict "root" $ "name" $name) }}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: {{ include "deployment.serviceAccountName" (dict "root" $ "name" $name) }}
---
{{- end }}
{{- end }}
"#
    .to_string()
}

fn clusterrole_tpl() -> String {
    r#"{{- $nodeCollectionEnabled := dig "collection" "nodes" "enabled" true (default dict .Values.heartbeat) -}}
{{- if $nodeCollectionEnabled }}
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: {{ include "deployment.heartbeatNodeClusterRoleName" . }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
rules:
  - apiGroups: [""]
    resources: ["nodes"]
    verbs: ["get", "list", "watch"]
  - apiGroups: ["metrics.k8s.io"]
    resources: ["nodes"]
    verbs: ["get", "list", "watch"]
{{- end }}
"#
    .to_string()
}

fn clusterrolebinding_tpl() -> String {
    r#"{{- $nodeCollectionEnabled := dig "collection" "nodes" "enabled" true (default dict .Values.heartbeat) -}}
{{- if $nodeCollectionEnabled }}
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: {{ include "deployment.heartbeatNodeClusterRoleName" . }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
subjects:
  - kind: ServiceAccount
    name: {{ include "deployment.managerServiceAccountName" . }}
    namespace: {{ .Release.Namespace }}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: {{ include "deployment.heartbeatNodeClusterRoleName" . }}
{{- end }}
"#
    .to_string()
}

/// Pull credentials for an Operator image served by the manager. The registry is the image's
/// host. A token install pulls with its token and an enrollment install with its one-hour
/// code, so the first Pod can start: that bootstrap Secret is a pure function of the values,
/// so two renders are identical. The chart does not render `<fullname>-registry` on a new
/// install. The Operator creates it with its own, longer-lived credential and keeps it
/// refreshed, so a GitOps tool that applies the chart again has nothing of the Operator's to
/// overwrite.
///
/// An enrollment code kept in a Secret (`management.enrollmentCodeSecret`) cannot be read at
/// render time, so it has no bootstrap Secret: supply `runtime.imagePullSecrets` for the first
/// pull.
fn registry_secret_tpl() -> String {
    r#"{{- $pull := dig "pullWithManagementToken" false .Values.runtime.image }}
{{- if $pull }}
{{- $credential := default .Values.management.token .Values.management.enrollmentCode }}
{{- if $credential }}
{{- $registry := first (splitList "/" .Values.runtime.image.repository) }}
{{- $user := default "deployment" .Values.management.name }}
apiVersion: v1
kind: Secret
metadata:
  name: {{ include "deployment.bootstrapPullSecretName" . }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
type: kubernetes.io/dockerconfigjson
data:
  .dockerconfigjson: {{ dict "auths" (dict $registry (dict "auth" (printf "%s:%s" $user $credential | b64enc))) | toJson | b64enc }}
{{- end }}
{{- /* Migration only (remove one release after migration is reported): an earlier chart rendered
<fullname>-registry and its Operator refreshed it in place. On upgrade, keep rendering the
Secret with the data it holds, unchanged, and tell Helm never to delete it: the Pod that
starts next may be on a node that has not cached its image, and the Operator that would
recreate the Secret cannot start without it. */ -}}
{{- if .Release.IsUpgrade }}
{{- $existing := lookup "v1" "Secret" .Release.Namespace (include "deployment.registrySecretName" .) }}
{{- /* Only a Secret this release owns: one the Operator created has no Helm ownership and Helm would refuse to adopt it. */ -}}
{{- if and $existing (eq (dig "metadata" "annotations" "meta.helm.sh/release-name" "" $existing) .Release.Name) (hasKey (default dict $existing.data) ".dockerconfigjson") }}
{{- if $credential }}
---
{{- end }}
apiVersion: v1
kind: Secret
metadata:
  name: {{ include "deployment.registrySecretName" . }}
  annotations:
    helm.sh/resource-policy: keep
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
type: kubernetes.io/dockerconfigjson
data:
  .dockerconfigjson: {{ index $existing.data ".dockerconfigjson" }}
{{- end }}
{{- end }}
{{- end }}
"#
    .to_string()
}

fn infrastructure_helpers_tpl() -> String {
    crate::postgres::HELPERS.into()
}

fn secret_tpl() -> String {
    r#"{{- if .Release.IsUpgrade -}}
  {{- $existing := lookup "v1" "Secret" .Release.Namespace (include "deployment.fullname" .) -}}
  {{- $currentInputs := "{}" -}}
  {{- if $existing -}}
    {{- if hasKey (default dict $existing.data) "input-values.json" -}}
      {{- $currentInputs = (index $existing.data "input-values.json" | b64dec) -}}
    {{- end -}}
  {{- end -}}
  {{- if ne $currentInputs (toJson .Values.inputValues) -}}
    {{- fail "inputValues cannot change through Helm after installation; edit deployment inputs in the deployment dashboard and keep the original Helm values" -}}
  {{- end -}}
{{- end -}}
{{- if and .Values.infrastructure .Values.infrastructureExistingSecret -}}
  {{- fail "Set either infrastructure or infrastructureExistingSecret, not both" -}}
{{- end -}}
{{- $createManagementSecret := not (include "deployment.credentialSecretName" .) -}}
{{- if or $createManagementSecret (ne (include "deployment.infrastructure" .) "{}") .Values.inputValues }}
apiVersion: v1
kind: Secret
metadata:
  name: {{ include "deployment.fullname" . }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
type: Opaque
stringData:
  {{- if $createManagementSecret }}
  {{- if .Values.management.enrollmentCode }}
  enrollment-code: {{ .Values.management.enrollmentCode | quote }}
  {{- /* Blank the token an earlier install stored. On upgrade Helm drops the
  old stringData key, but the Secret keeps its stored value. */}}
  sync-token: ""
  {{- else }}
  sync-token: {{ .Values.management.token | quote }}
  {{- end }}
  {{- end }}
  {{- if ne (include "deployment.infrastructure" .) "{}" }}
  external-bindings.json: {{ include "deployment.infrastructure" . | quote }}
  {{- end }}
  {{- if .Values.inputValues }}
  input-values.json: {{ toJson .Values.inputValues | quote }}
  {{- end }}
{{- end }}
"#
    .to_string()
}

fn configmap_tpl() -> String {
    r#"{{- $defaultStackSettings := dict "deploymentModel" "pull" "updates" .Values.management.updates "telemetry" .Values.management.telemetry "heartbeats" .Values.management.healthChecks -}}
{{- $stackSettings := deepCopy (default $defaultStackSettings .Values.stackSettings) -}}
{{- $kubernetes := deepCopy (default dict (get $stackSettings "kubernetes")) -}}
{{- $cluster := deepCopy (default dict (get $kubernetes "cluster")) -}}
{{- $requestedNamespace := default .Release.Namespace (get $cluster "namespace") -}}
{{- if ne $requestedNamespace .Release.Namespace -}}
  {{- fail "The Kubernetes workload namespace must match the Helm release namespace so the agent can use its chart-owned Secret and ServiceAccount." -}}
{{- end -}}
{{- $_ := set $cluster "namespace" .Release.Namespace -}}
{{- if not (get $cluster "ownership") -}}
  {{- $_ := set $cluster "ownership" "external" -}}
{{- end -}}
{{- $_ := set $kubernetes "cluster" $cluster -}}
{{- $_ := set $stackSettings "kubernetes" $kubernetes -}}
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ include "deployment.fullname" . }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
data:
  stack.json: |-
{{ .Files.Get "files/stack.json" | indent 4 }}
  stack-settings.json: {{ toJson $stackSettings | quote }}
  services.json: {{ toJson .Values.services | quote }}
  public-endpoints.json: {{ toJson (default dict .Values.publicEndpoints) | quote }}
  {{- with .Chart.Annotations }}
  {{- if index . "setup.alien.dev/release-id" }}
  setup-release-id: {{ index . "setup.alien.dev/release-id" | quote }}
  setup-fingerprint: {{ index . "setup.alien.dev/fingerprint" | quote }}
  {{- end }}
  {{- end }}
"#
    .to_string()
}

fn runtime_cleanup_scope_tpl() -> String {
    r#"{{- $scopeName := include "deployment.releaseScopedName" (dict "root" . "suffix" "-runtime-scope") -}}
{{- $requestedLabelKey := default "alien.dev/deployment" .Values.logCollector.scope.deploymentLabelKey -}}
{{- $requestedLegacyLabelKey := default "" .Values.logCollector.scope.legacyDeploymentLabelKey -}}
{{- $requestedLabelValue := include "deployment.runtimeLabelValue" . -}}
{{- if not (hasSuffix "/deployment" $requestedLabelKey) -}}
  {{- fail "The runtime cleanup deployment label key must end in '/deployment' because runtime ownership labels are domain-qualified." -}}
{{- end -}}
{{- $requestedResourceLabelKey := printf "%s/resource" (trimSuffix "/deployment" $requestedLabelKey) -}}
{{- if or (gt (len $requestedLabelKey) 264) (not (regexMatch "^[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?)*/deployment$" $requestedLabelKey)) -}}
  {{- fail "The runtime cleanup deployment label key is not a valid Kubernetes label key." -}}
{{- end -}}
{{- if and $requestedLegacyLabelKey (or (eq $requestedLegacyLabelKey $requestedLabelKey) (gt (len $requestedLegacyLabelKey) 264) (not (regexMatch "^[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?)*/deployment$" $requestedLegacyLabelKey))) -}}
  {{- fail "The legacy runtime cleanup deployment label key must be empty or a distinct valid Kubernetes label key." -}}
{{- end -}}
{{- if or (gt (len $requestedLabelValue) 63) (not (regexMatch "^[A-Za-z0-9]([-A-Za-z0-9_.]*[A-Za-z0-9])?$" $requestedLabelValue)) -}}
  {{- fail "The runtime cleanup deployment label value is not a valid non-empty Kubernetes label value." -}}
{{- end -}}
{{- $existing := lookup "v1" "ConfigMap" .Release.Namespace $scopeName -}}
{{- $firstSafeRevision := .Release.Revision -}}
{{- if $existing -}}
  {{- $annotations := default dict $existing.metadata.annotations -}}
  {{- $labels := default dict $existing.metadata.labels -}}
  {{- $data := default dict $existing.data -}}
  {{- if or (ne (index $annotations "meta.helm.sh/release-name") .Release.Name) (ne (index $annotations "meta.helm.sh/release-namespace") .Release.Namespace) (ne (index $labels "app.kubernetes.io/managed-by") .Release.Service) (ne (index $labels "app.kubernetes.io/instance") .Release.Name) (ne (index $labels "alien.dev/runtime-cleanup-scope") "v2") (not (default false $existing.immutable)) (ne (len $data) 6) (ne (index $data "version") "2") (not (hasKey $data "labelKey")) (not (hasKey $data "legacyLabelKey")) (not (hasKey $data "labelValue")) (not (hasKey $data "resourceLabelKey")) (not (hasKey $data "firstSafeRevision")) -}}
    {{- fail (printf "ConfigMap %s/%s does not match the immutable runtime cleanup scope owned by this exact Helm release. Refusing adoption." .Release.Namespace $scopeName) -}}
  {{- end -}}
  {{- if or (ne (index $data "labelKey") $requestedLabelKey) (ne (index $data "legacyLabelKey") $requestedLegacyLabelKey) (ne (index $data "labelValue") $requestedLabelValue) (ne (index $data "resourceLabelKey") $requestedResourceLabelKey) -}}
    {{- fail (printf "Runtime cleanup scope is pinned to %s=%s; refusing to change it to %s=%s because uninstall cleanup authority must remain bound to the original deployment." (index $data "labelKey") (index $data "labelValue") $requestedLabelKey $requestedLabelValue) -}}
  {{- end -}}
  {{- $firstSafeRevision = index $data "firstSafeRevision" -}}
{{- end }}
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ $scopeName }}
  namespace: {{ .Release.Namespace }}
  annotations:
    meta.helm.sh/release-name: {{ .Release.Name | quote }}
    meta.helm.sh/release-namespace: {{ .Release.Namespace | quote }}
  labels:
    app.kubernetes.io/managed-by: {{ .Release.Service | quote }}
    app.kubernetes.io/instance: {{ .Release.Name | quote }}
    alien.dev/runtime-cleanup-scope: "v2"
immutable: true
data:
  version: "2"
  labelKey: {{ $requestedLabelKey | quote }}
  legacyLabelKey: {{ $requestedLegacyLabelKey | quote }}
  labelValue: {{ $requestedLabelValue | quote }}
  resourceLabelKey: {{ $requestedResourceLabelKey | quote }}
  firstSafeRevision: {{ $firstSafeRevision | quote }}
"#
    .to_string()
}

fn runtime_cleanup_history_prune_tpl() -> String {
    r#"{{- $cleanup := dig "cleanup" "onUninstall" dict .Values.runtime -}}
{{- $stack := .Files.Get "files/stack.json" | fromJson -}}
{{- $runtimeRoots := list -}}
{{- $runtimeBuilds := list -}}
{{- range $entry := values (default dict $stack.resources) -}}
  {{- if has (default "" $entry.config.type) (list "container" "worker" "daemon") -}}
    {{- $runtimeRootName := include "deployment.resourceName" (dict "root" $ "name" $entry.config.id) -}}
    {{- $runtimeRoots = append $runtimeRoots (dict "name" $runtimeRootName "resourceId" $entry.config.id) -}}
  {{- end -}}
  {{- if eq (default "" $entry.config.type) "build" -}}
    {{- $runtimeBuildName := include "deployment.resourceName" (dict "root" $ "name" (printf "build-%s" $entry.config.id)) -}}
    {{- $runtimeBuilds = append $runtimeBuilds (dict "name" $runtimeBuildName "resourceId" $entry.config.id) -}}
  {{- end -}}
{{- end -}}
{{- if .Release.IsUpgrade -}}
{{- $backend := dig "helmHistoryBackend" "secret" $cleanup -}}
{{- $pruneName := include "deployment.releaseScopedName" (dict "root" . "suffix" "-history-prune") -}}
{{- $scopeName := include "deployment.releaseScopedName" (dict "root" . "suffix" "-runtime-scope") -}}
{{- $existingScope := lookup "v1" "ConfigMap" .Release.Namespace $scopeName -}}
{{- $firstSafeRevision := .Release.Revision -}}
{{- $migrationLabelKey := default "alien.dev/deployment" .Values.logCollector.scope.deploymentLabelKey -}}
{{- $migrationLegacyLabelKey := default "" .Values.logCollector.scope.legacyDeploymentLabelKey -}}
{{- $migrationLabelValue := include "deployment.runtimeLabelValue" . -}}
{{- if $existingScope -}}
  {{- $scopeData := default dict $existingScope.data -}}
  {{- $firstSafeRevision = index $scopeData "firstSafeRevision" -}}
  {{- $migrationLabelKey = index $scopeData "labelKey" -}}
  {{- $migrationLegacyLabelKey = index $scopeData "legacyLabelKey" -}}
  {{- $migrationLabelValue = index $scopeData "labelValue" -}}
{{- end -}}
{{- if and (gt (int $firstSafeRevision) 1) (gt (int .Release.Revision) (int $firstSafeRevision)) -}}
{{- $historyRecordName := printf "sh.helm.release.v1.%s.v%d" .Release.Name (.Release.Revision | int) -}}
{{- $historyProof := randAlphaNum 32 -}}
apiVersion: batch/v1
kind: Job
metadata:
  name: {{ $pruneName }}
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
  annotations:
    "helm.sh/hook": post-upgrade
    "helm.sh/hook-weight": "124"
    "helm.sh/hook-delete-policy": before-hook-creation,hook-succeeded
spec:
  # A failed prune Job stays for debugging, then Kubernetes removes it.
  ttlSecondsAfterFinished: 86400
  backoffLimit: 0
  template:
    metadata:
      labels:
        {{- include "deployment.hookLabels" . | nindent 8 }}
    spec:
      serviceAccountName: {{ include "deployment.managerServiceAccountName" . }}
      restartPolicy: Never
      {{- with $.Values.runtime.imagePullSecrets }}
      imagePullSecrets:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
        seccompProfile:
          type: RuntimeDefault
      volumes:
        - name: tmp
          emptyDir:
            sizeLimit: 64Mi
        - name: current-history
          {{- if eq $backend "secret" }}
          secret:
            secretName: {{ $historyRecordName | quote }}
            optional: true
          {{- else }}
          configMap:
            name: {{ $historyRecordName | quote }}
            optional: true
          {{- end }}
      containers:
        - name: prune-unsafe-history
          image: {{ include "deployment.image" (dict "root" $ "repository" (dig "image" "repository" "alpine/k8s" $cleanup) "tag" (dig "image" "tag" "1.32.0" $cleanup) "digest" (dig "image" "digest" "" $cleanup)) | quote }}
          imagePullPolicy: {{ dig "image" "pullPolicy" "IfNotPresent" $cleanup }}
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities:
              drop: [ALL]
          resources:
            requests:
              cpu: 50m
              memory: 64Mi
            limits:
              memory: 256Mi
          command:
            - /bin/sh
            - -ec
            - |
              history_kind={{ $backend | quote }}
              namespace={{ .Release.Namespace | quote }}
              release_name={{ .Release.Name | quote }}
              first_safe_revision={{ $firstSafeRevision | quote }}
              history_proof={{ $historyProof | quote }}
              migration_label_key={{ $migrationLabelKey | quote }}
              migration_legacy_label_key={{ $migrationLegacyLabelKey | quote }}
              migration_label_value={{ $migrationLabelValue | quote }}
              migration_resource_label_key="${migration_label_key%/deployment}/resource"
              migration_legacy_resource_label_key=""
              if [ -n "$migration_legacy_label_key" ]; then
                migration_legacy_resource_label_key="${migration_legacy_label_key%/deployment}/resource"
              fi
              migration_label_go_template='{{ "{{" }} with index .metadata.labels "'$migration_label_key'" {{ "}}" }}{{ "{{" }} . {{ "}}" }}{{ "{{" }} end {{ "}}" }}'
              migration_legacy_label_go_template='{{ "{{" }} with index .metadata.labels "'$migration_legacy_label_key'" {{ "}}" }}{{ "{{" }} . {{ "}}" }}{{ "{{" }} end {{ "}}" }}'
              migration_resource_go_template='{{ "{{" }} with index .metadata.labels "'$migration_resource_label_key'" {{ "}}" }}{{ "{{" }} . {{ "}}" }}{{ "{{" }} end {{ "}}" }}'
              migration_legacy_resource_go_template='{{ "{{" }} with index .metadata.labels "'$migration_legacy_resource_label_key'" {{ "}}" }}{{ "{{" }} . {{ "}}" }}{{ "{{" }} end {{ "}}" }}'
              if [ "$first_safe_revision" -lt 1 ] || [ "$first_safe_revision" -gt {{ .Release.Revision }} ]; then
                echo "The runtime cleanup scope has an invalid first safe Helm revision; refusing history pruning." >&2
                exit 1
              fi
              if ! base64 -d /history/release | gzip -d | grep -F -q "$history_proof"; then
                echo "The configured Helm history backend does not contain this exact pending upgrade; refusing history pruning." >&2
                exit 1
              fi
              migration_complete=true
              if ! kubectl -n "$namespace" get deployments.apps,statefulsets.apps,daemonsets.apps,jobs.batch -l managed-by=runtime -o jsonpath='{range .items[*]}{.metadata.name}{"\t"}{.metadata.labels}{"\n"}{end}' > /tmp/runtime-roots 2>/tmp/migration-error; then
                cat /tmp/migration-error >&2
                echo "Cannot list runtime workloads; refusing history pruning." >&2
                exit 1
              fi
              while IFS= read -r root_line; do
                [ -n "$root_line" ] || continue
                if ! printf '%s' "$root_line" | grep -F -q '/deployment:'; then
                  migration_complete=false
                fi
              done < /tmp/runtime-roots
              {{- range $runtimeRoot := $runtimeRoots }}
              migration_root={{ $runtimeRoot.name | quote }}
              migration_resource_id={{ $runtimeRoot.resourceId | quote }}
              for migration_kind in deployment.apps statefulset.apps daemonset.apps; do
                migration_error=/tmp/migration-error
                if root_managed_by="$(kubectl -n "$namespace" get "$migration_kind" "$migration_root" -o jsonpath='{.metadata.labels.managed-by}' 2>"$migration_error")"; then
                  if [ "$root_managed_by" = runtime ]; then
                    root_scope="$(kubectl -n "$namespace" get "$migration_kind" "$migration_root" -o "go-template=$migration_label_go_template")"
                    root_resource="$(kubectl -n "$namespace" get "$migration_kind" "$migration_root" -o "go-template=$migration_resource_go_template")"
                    root_legacy_scope=""
                    root_legacy_resource=""
                    if [ -n "$migration_legacy_label_key" ]; then
                      root_legacy_scope="$(kubectl -n "$namespace" get "$migration_kind" "$migration_root" -o "go-template=$migration_legacy_label_go_template")"
                      root_legacy_resource="$(kubectl -n "$namespace" get "$migration_kind" "$migration_root" -o "go-template=$migration_legacy_resource_go_template")"
                    fi
                    if [ "$root_scope" = "$migration_label_value" ] && [ "$root_resource" = "$migration_resource_id" ]; then
                      :
                    elif [ -n "$migration_legacy_label_key" ] && [ "$root_legacy_scope" = "$migration_label_value" ] && [ "$root_legacy_resource" = "$migration_resource_id" ]; then
                      :
                    else
                      migration_complete=false
                    fi
                  fi
                elif ! grep -q '(NotFound)' "$migration_error"; then
                  cat "$migration_error" >&2
                  echo "Cannot verify runtime workload ownership migration; refusing history pruning." >&2
                  exit 1
                fi
              done
              {{- end }}
              {{- range $runtimeBuild := $runtimeBuilds }}
              migration_root={{ $runtimeBuild.name | quote }}
              migration_resource_id={{ $runtimeBuild.resourceId | quote }}
              migration_error=/tmp/migration-error
              if root_managed_by="$(kubectl -n "$namespace" get job.batch "$migration_root" -o jsonpath='{.metadata.labels.managed-by}' 2>"$migration_error")"; then
                root_component="$(kubectl -n "$namespace" get job.batch "$migration_root" -o jsonpath='{.metadata.labels.component}')"
                root_app="$(kubectl -n "$namespace" get job.batch "$migration_root" -o jsonpath='{.metadata.labels.app}')"
                root_scope="$(kubectl -n "$namespace" get job.batch "$migration_root" -o "go-template=$migration_label_go_template")"
                root_resource="$(kubectl -n "$namespace" get job.batch "$migration_root" -o "go-template=$migration_resource_go_template")"
                root_legacy_scope=""
                root_legacy_resource=""
                if [ -n "$migration_legacy_label_key" ]; then
                  root_legacy_scope="$(kubectl -n "$namespace" get job.batch "$migration_root" -o "go-template=$migration_legacy_label_go_template")"
                  root_legacy_resource="$(kubectl -n "$namespace" get job.batch "$migration_root" -o "go-template=$migration_legacy_resource_go_template")"
                fi
                if [ "$root_managed_by" != runtime ] || [ "$root_component" != build ] || [ "$root_app" != "$migration_root" ]; then
                  migration_complete=false
                elif [ "$root_scope" = "$migration_label_value" ] && [ "$root_resource" = "$migration_resource_id" ]; then
                  :
                elif [ -n "$migration_legacy_label_key" ] && [ "$root_legacy_scope" = "$migration_label_value" ] && [ "$root_legacy_resource" = "$migration_resource_id" ]; then
                  :
                else
                  migration_complete=false
                fi
              elif ! grep -q '(NotFound)' "$migration_error"; then
                cat "$migration_error" >&2
                echo "Cannot verify Build Job ownership migration; refusing history pruning." >&2
                exit 1
              fi
              {{- end }}
              if [ "$migration_complete" != true ]; then
                echo "Runtime workload ownership migration is incomplete; retaining the legacy Helm rollback revision."
                exit 0
              fi
              scratch=/tmp/validated-history
              : > "$scratch"
              revision=1
              while [ "$revision" -lt "$first_safe_revision" ]; do
                record="sh.helm.release.v1.$release_name.v$revision"
                error_file="/tmp/history-$revision.err"
                if ! kubectl -n "$namespace" get "$history_kind" "$record" -o name >/dev/null 2>"$error_file"; then
                  if grep -q '(NotFound)' "$error_file"; then
                    revision=$((revision + 1))
                    continue
                  fi
                  cat "$error_file" >&2
                  exit 1
                fi
                owner="$(kubectl -n "$namespace" get "$history_kind" "$record" -o jsonpath='{.metadata.labels.owner}')"
                record_release="$(kubectl -n "$namespace" get "$history_kind" "$record" -o jsonpath='{.metadata.labels.name}')"
                record_revision="$(kubectl -n "$namespace" get "$history_kind" "$record" -o jsonpath='{.metadata.labels.version}')"
                record_kind="$(kubectl -n "$namespace" get "$history_kind" "$record" -o jsonpath='{.kind}')"
                if [ "$history_kind" = secret ]; then
                  record_type="$(kubectl -n "$namespace" get secret "$record" -o jsonpath='{.type}')"
                  expected_kind=Secret
                  expected_type=helm.sh/release.v1
                else
                  record_type=configmap
                  expected_kind=ConfigMap
                  expected_type=configmap
                fi
                if [ "$owner" != helm ] || [ "$record_release" != "$release_name" ] || [ "$record_revision" != "$revision" ] || [ "$record_kind" != "$expected_kind" ] || [ "$record_type" != "$expected_type" ]; then
                  echo "Helm history record $namespace/$record has foreign or malformed ownership; refusing history pruning." >&2
                  exit 1
                fi
                printf '%s\n' "$revision" >> "$scratch"
                revision=$((revision + 1))
              done
              prior_revision=$((first_safe_revision - 1))
              while IFS= read -r revision; do
                [ -n "$revision" ] || continue
                [ "$revision" -ne "$prior_revision" ] || continue
                record="sh.helm.release.v1.$release_name.v$revision"
                kubectl -n "$namespace" delete "$history_kind" "$record" --wait=false
              done < "$scratch"
              if grep -qx "$prior_revision" "$scratch"; then
                record="sh.helm.release.v1.$release_name.v$prior_revision"
                kubectl -n "$namespace" delete "$history_kind" "$record" --wait=false
              fi
          volumeMounts:
            - name: current-history
              mountPath: /history
              readOnly: true
            - name: tmp
              mountPath: /tmp
{{- end }}
{{- end }}
"#
    .to_string()
}

fn cleanup_job_tpl() -> String {
    r#"{{- $cleanup := dig "cleanup" "onUninstall" dict .Values.runtime -}}
{{- $cleanupLabelKey := default "alien.dev/deployment" .Values.logCollector.scope.deploymentLabelKey -}}
{{- $legacyCleanupLabelKey := default "" .Values.logCollector.scope.legacyDeploymentLabelKey -}}
{{- $cleanupLabelValue := include "deployment.runtimeLabelValue" . -}}
{{- $cleanupResourceLabelKey := printf "%s/resource" (trimSuffix "/deployment" $cleanupLabelKey) -}}
{{- $legacyCleanupResourceLabelKey := "" -}}
{{- if $legacyCleanupLabelKey -}}
  {{- $legacyCleanupResourceLabelKey = printf "%s/resource" (trimSuffix "/deployment" $legacyCleanupLabelKey) -}}
{{- end -}}
{{- $stack := .Files.Get "files/stack.json" | fromJson -}}
{{- $sandboxIds := list -}}
{{- range $entry := values (default dict $stack.resources) -}}
  {{- if eq (default "" $entry.config.type) "sandbox" -}}
    {{- $sandboxIds = append $sandboxIds $entry.config.id -}}
  {{- end -}}
{{- end -}}
{{- if dig "enabled" true $cleanup }}
apiVersion: batch/v1
kind: Job
metadata:
  name: {{ include "deployment.releaseScopedName" (dict "root" . "suffix" "-cleanup") }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
  annotations:
    "helm.sh/hook": pre-delete
    "helm.sh/hook-weight": "-10"
    "helm.sh/hook-delete-policy": before-hook-creation,hook-succeeded
    # Argo CD does not run Helm's pre-delete hooks. This is its own PreDelete hook (Argo CD 3.3
    # and newer): the Job runs when the Application is deleted, before its resources go.
    argocd.argoproj.io/hook: PreDelete
    argocd.argoproj.io/hook-delete-policy: HookSucceeded
spec:
  # A failed cleanup Job stays for debugging, then Kubernetes removes it.
  ttlSecondsAfterFinished: 86400
  backoffLimit: 1
  template:
    metadata:
      labels:
        {{- include "deployment.hookLabels" . | nindent 8 }}
    spec:
      serviceAccountName: {{ include "deployment.managerServiceAccountName" . }}
      restartPolicy: Never
      {{- with $.Values.runtime.imagePullSecrets }}
      imagePullSecrets:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
        seccompProfile:
          type: RuntimeDefault
      volumes:
        - name: tmp
          emptyDir:
            sizeLimit: 64Mi
      containers:
        - name: cleanup
          image: {{ include "deployment.image" (dict "root" $ "repository" (dig "image" "repository" "alpine/k8s" $cleanup) "tag" (dig "image" "tag" "1.32.0" $cleanup) "digest" (dig "image" "digest" "" $cleanup)) | quote }}
          imagePullPolicy: {{ dig "image" "pullPolicy" "IfNotPresent" $cleanup }}
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities:
              drop: [ALL]
          resources:
            requests:
              cpu: 50m
              memory: 64Mi
            limits:
              memory: 256Mi
          volumeMounts:
            - name: tmp
              mountPath: /tmp
          command:
            - /bin/sh
            - -ec
            - |
              namespace={{ .Release.Namespace | quote }}
              scope_name={{ include "deployment.releaseScopedName" (dict "root" . "suffix" "-runtime-scope") | quote }}
              expected_label_key="$(printf '%s' {{ $cleanupLabelKey | b64enc | quote }} | base64 -d)"
              expected_legacy_label_key="$(printf '%s' {{ $legacyCleanupLabelKey | b64enc | quote }} | base64 -d)"
              expected_label_value="$(printf '%s' {{ $cleanupLabelValue | b64enc | quote }} | base64 -d)"
              expected_resource_label_key="$(printf '%s' {{ $cleanupResourceLabelKey | b64enc | quote }} | base64 -d)"
              expected_legacy_resource_label_key="$(printf '%s' {{ $legacyCleanupResourceLabelKey | b64enc | quote }} | base64 -d)"
              expected_release_name="$(printf '%s' {{ .Release.Name | b64enc | quote }} | base64 -d)"
              expected_release_namespace="$(printf '%s' {{ .Release.Namespace | b64enc | quote }} | base64 -d)"
              expected_release_service="$(printf '%s' {{ .Release.Service | b64enc | quote }} | base64 -d)"
              # One field per line: BusyBox ash `read` collapses empty IFS fields,
              # and the optional legacy label key is empty on default-domain charts.
              scope_contract="$(kubectl -n "$namespace" get configmap "$scope_name" -o go-template='{{ "{{" }} printf "%t\n%d\n%s\n%s\n%s\n%s\n%s\n%s\n%s\n%s\n%s\n%s\n%s\n" .immutable (len .data) (index .data "version") (index .data "labelKey") (index .data "legacyLabelKey") (index .data "labelValue") (index .data "resourceLabelKey") (index .data "firstSafeRevision") (index .metadata.annotations "meta.helm.sh/release-name") (index .metadata.annotations "meta.helm.sh/release-namespace") (index .metadata.labels "app.kubernetes.io/managed-by") (index .metadata.labels "app.kubernetes.io/instance") (index .metadata.labels "alien.dev/runtime-cleanup-scope") {{ "}}" }}')"
              {
                read -r scope_immutable
                read -r scope_data_count
                read -r scope_version
                read -r deployment_label_key
                read -r legacy_deployment_label_key
                read -r deployment_label_value
                read -r resource_label_key
                read -r first_safe_revision
                read -r scope_release_name
                read -r scope_release_namespace
                read -r scope_release_service
                read -r scope_release_instance
                read -r scope_marker
              } <<EOF
              $scope_contract
              EOF
              if [ "$scope_immutable" != true ] || [ "$scope_data_count" != 6 ] || [ "$scope_version" != 2 ] || [ "$deployment_label_key" != "$expected_label_key" ] || [ "$legacy_deployment_label_key" != "$expected_legacy_label_key" ] || [ "$deployment_label_value" != "$expected_label_value" ] || [ "$resource_label_key" != "$expected_resource_label_key" ] || [ "$scope_release_name" != "$expected_release_name" ] || [ "$scope_release_namespace" != "$expected_release_namespace" ] || [ "$scope_release_service" != "$expected_release_service" ] || [ "$scope_release_instance" != "$expected_release_name" ] || [ "$scope_marker" != v2 ]; then
                echo "Runtime cleanup scope contract does not match this Helm release; refusing namespace cleanup." >&2
                exit 1
              fi
              case "$first_safe_revision" in
                ''|*[!0-9]*) echo "Runtime cleanup scope carries an invalid first safe revision; refusing namespace cleanup." >&2; exit 1 ;;
              esac
              if [ "$first_safe_revision" -lt 1 ] || [ "$first_safe_revision" -gt {{ .Release.Revision }} ]; then
                echo "Runtime cleanup scope carries an impossible first safe revision; refusing namespace cleanup." >&2
                exit 1
              fi
              if [ "${#deployment_label_key}" -gt 264 ] || ! printf '%s' "$deployment_label_key" | grep -Eq '^[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?(\.[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?)*/deployment$'; then
                echo "Runtime cleanup scope contains an invalid Kubernetes label key; refusing namespace cleanup." >&2
                exit 1
              fi
              if [ "${#deployment_label_value}" -gt 63 ] || ! printf '%s' "$deployment_label_value" | grep -Eq '^[A-Za-z0-9]([-A-Za-z0-9_.]*[A-Za-z0-9])?$'; then
                echo "Runtime cleanup scope contains an invalid Kubernetes label value; refusing namespace cleanup." >&2
                exit 1
              fi
              deployment_label_go_template='{{ "{{" }} with index .metadata.labels "'$deployment_label_key'" {{ "}}" }}{{ "{{" }} . {{ "}}" }}{{ "{{" }} end {{ "}}" }}'
              legacy_deployment_label_go_template='{{ "{{" }} with index .metadata.labels "'$legacy_deployment_label_key'" {{ "}}" }}{{ "{{" }} . {{ "}}" }}{{ "{{" }} end {{ "}}" }}'
              resource_label_go_template='{{ "{{" }} with index .metadata.labels "'$resource_label_key'" {{ "}}" }}{{ "{{" }} . {{ "}}" }}{{ "{{" }} end {{ "}}" }}'
              legacy_resource_label_go_template='{{ "{{" }} with index .metadata.labels "'$expected_legacy_resource_label_key'" {{ "}}" }}{{ "{{" }} . {{ "}}" }}{{ "{{" }} end {{ "}}" }}'
              selector="managed-by=runtime,$deployment_label_key=$deployment_label_value"
              selectors="$selector"
              if [ -n "$legacy_deployment_label_key" ]; then
                selectors="$selectors managed-by=runtime,$legacy_deployment_label_key=$deployment_label_value"
              fi
              scratch=/tmp/alien-runtime-cleanup
              mkdir -p "$scratch"
              : > "$scratch/env-secrets"
              : > "$scratch/registry-secrets"
              : > "$scratch/pvcs"
              : > "$scratch/pending-deletions"
              resource_exists() {
                object="$1"
                error_file="$scratch/get-error"
                if kubectl -n "$namespace" get "$object" -o name >/dev/null 2>"$error_file"; then
                  return 0
                fi
                if grep -q '(NotFound)' "$error_file"; then
                  return 1
                fi
                cat "$error_file" >&2
                echo "Refusing cleanup: cannot determine whether $object still exists." >&2
                exit 1
              }

              # Stop the exact Helm-owned manager before taking the cleanup
              # snapshot. Otherwise its reconciliation loop could recreate a
              # scoped dependent after the Job has already listed it.
              manager_name={{ include "deployment.fullname" . | quote }}
              if resource_exists "deployment/$manager_name"; then
                # Helm stamps ownership annotations on the Deployment; a GitOps
                # tool that renders the chart itself (Argo CD) does not, and its
                # label tracking overwrites app.kubernetes.io/instance. The chart
                # therefore also labels the manager Deployment with its release
                # name. Accept either proof; anything else is refused.
                manager_contract="$(kubectl -n "$namespace" get deployment "$manager_name" -o 'jsonpath={.metadata.annotations.meta\.helm\.sh/release-name}{"\n"}{.metadata.annotations.meta\.helm\.sh/release-namespace}{"\n"}{.metadata.labels.app\.kubernetes\.io/managed-by}{"\n"}{.metadata.labels.app\.kubernetes\.io/instance}{"\n"}{.metadata.labels.alien\.dev/helm-release}{"\n"}{.metadata.namespace}{"\n"}')" || {
                  echo "Refusing cleanup: cannot read manager Deployment $namespace/$manager_name." >&2
                  exit 1
                }
                # One field per line: BusyBox ash `read` collapses empty IFS fields.
                {
                  read -r manager_release_name
                  read -r manager_release_namespace
                  read -r manager_release_service
                  read -r manager_release_instance
                  read -r manager_chart_release
                  read -r manager_namespace
                } <<EOF
              $manager_contract
              EOF
                manager_owned=false
                if [ "$manager_release_name" = "$expected_release_name" ] && [ "$manager_release_namespace" = "$expected_release_namespace" ] && [ "$manager_release_service" = "$expected_release_service" ] && [ "$manager_release_instance" = "$expected_release_name" ]; then
                  manager_owned=true
                elif [ "$manager_chart_release" = "$expected_release_name" ] && [ "$manager_namespace" = "$expected_release_namespace" ]; then
                  manager_owned=true
                fi
                if [ "$manager_owned" != true ]; then
                  echo "Manager Deployment $namespace/$manager_name is not owned by this exact Helm release; refusing cleanup." >&2
                  exit 1
                fi
                kubectl -n "$namespace" delete deployment "$manager_name" --cascade=foreground --wait=false
                manager_delete_seconds_remaining=75
                while resource_exists "deployment/$manager_name"; do
                  if [ "$manager_delete_seconds_remaining" -le 0 ]; then
                    echo "Timed out waiting for manager Deployment $namespace/$manager_name to stop before runtime cleanup." >&2
                    exit 1
                  fi
                  sleep 1
                  manager_delete_seconds_remaining=$((manager_delete_seconds_remaining - 1))
                done
              fi

              # Legacy sandbox objects are ambiguous in a shared namespace:
              # their names and labels did not include deployment identity.
              # Refuse a successful uninstall instead of adopting or deleting
              # an object that can belong to a sibling release.
              {{- range $sandboxId := $sandboxIds }}
              sandbox_id="$(printf '%s' {{ $sandboxId | b64enc | quote }} | base64 -d)"
              sandbox_selector="alien.dev/sandbox=$sandbox_id"
              sandbox_pods="$scratch/sandbox-pods"
              if ! kubectl -n "$namespace" get pods -l "$sandbox_selector" -o name >"$sandbox_pods" 2>"$scratch/list-error"; then
                cat "$scratch/list-error" >&2
                echo "Refusing cleanup: cannot list sandbox Pods." >&2
                exit 1
              fi
              while IFS= read -r sandbox_pod; do
                [ -n "$sandbox_pod" ] || continue
                pod_scope="$(kubectl -n "$namespace" get "$sandbox_pod" -o "go-template=$deployment_label_go_template")"
                if [ -z "$pod_scope" ] && [ -n "$legacy_deployment_label_key" ]; then
                  pod_scope="$(kubectl -n "$namespace" get "$sandbox_pod" -o "go-template=$legacy_deployment_label_go_template")"
                fi
                if [ -z "$pod_scope" ]; then
                  echo "Sandbox Pod $namespace/$sandbox_pod has ambiguous legacy ownership; label it for this deployment after verifying ownership before uninstall." >&2
                  exit 1
                fi
              done < "$sandbox_pods"
              capability_secret="alien-sandbox-$sandbox_id-capability"
              if resource_exists "secret/$capability_secret"; then
                capability_owner="$(kubectl -n "$namespace" get secret "$capability_secret" -o jsonpath='{.metadata.labels.alien\.dev/sandbox}')"
                capability_scope="$(kubectl -n "$namespace" get secret "$capability_secret" -o "go-template=$deployment_label_go_template")"
                if [ -z "$capability_scope" ] && [ -n "$legacy_deployment_label_key" ]; then
                  capability_scope="$(kubectl -n "$namespace" get secret "$capability_secret" -o "go-template=$legacy_deployment_label_go_template")"
                fi
                if [ "$capability_owner" != "$sandbox_id" ] || [ "$capability_scope" != "$deployment_label_value" ]; then
                  echo "Sandbox capability Secret $namespace/$capability_secret has ambiguous legacy ownership; label it for this deployment after verifying ownership before uninstall." >&2
                  exit 1
                fi
              fi
              {{- end }}

              # Record the exact dependency graph before deleting its scoped
              # workload roots. This migrates objects created by older
              # Operators that did not yet stamp the deployment scope label.
              for cleanup_selector in $selectors; do
              workloads="$scratch/workloads"
              if ! kubectl -n "$namespace" get deployments.apps,statefulsets.apps,daemonsets.apps -l "$cleanup_selector" -o name >"$workloads" 2>"$scratch/list-error"; then
                cat "$scratch/list-error" >&2
                echo "Refusing cleanup: cannot list runtime workloads." >&2
                exit 1
              fi
              while IFS= read -r workload; do
                [ -n "$workload" ] || continue
                workload_name="${workload#*/}"
                resource_id="$(kubectl -n "$namespace" get "$workload" -o "go-template=$resource_label_go_template")"
                if [ -z "$resource_id" ] && [ -n "$legacy_deployment_label_key" ]; then
                  resource_id="$(kubectl -n "$namespace" get "$workload" -o "go-template=$legacy_resource_label_go_template")"
                fi
                if [ -n "$resource_id" ]; then
                  kubectl -n "$namespace" get "$workload" -o jsonpath='{range .spec.template.spec.containers[*].env[*]}{.valueFrom.secretKeyRef.name}{"\n"}{end}{range .spec.template.spec.initContainers[*].env[*]}{.valueFrom.secretKeyRef.name}{"\n"}{end}' > "$scratch/workload-env-secrets"
                  while IFS= read -r secret_name; do
                    [ -n "$secret_name" ] && printf '%s\t%s\n' "$secret_name" "$resource_id" >> "$scratch/env-secrets"
                  done < "$scratch/workload-env-secrets"
                fi
                kubectl -n "$namespace" get "$workload" -o jsonpath='{range .spec.template.spec.imagePullSecrets[*]}{.name}{"\n"}{end}' > "$scratch/workload-registry-secrets"
                while IFS= read -r secret_name; do
                  [ -n "$secret_name" ] && printf '%s\t%s\n' "$secret_name" "$workload_name" >> "$scratch/registry-secrets"
                done < "$scratch/workload-registry-secrets"
                case "$workload" in
                  statefulset.apps/*)
                    kubectl -n "$namespace" get "$workload" -o jsonpath='{range .spec.volumeClaimTemplates[*]}{.metadata.name}{"\n"}{end}' > "$scratch/workload-pvcs"
                    while IFS= read -r claim_name; do
                      [ -n "$claim_name" ] && printf '%s\t%s\n' "$claim_name" "$workload_name" >> "$scratch/pvcs"
                    done < "$scratch/workload-pvcs"
                    ;;
                esac
              done < "$workloads"
              done

              for cleanup_selector in $selectors; do
              kubectl -n "$namespace" get deployments.apps,statefulsets.apps,daemonsets.apps,replicasets.apps,jobs.batch,pods,services,configmaps,secrets,networkpolicies.networking.k8s.io -l "$cleanup_selector" -o name >> "$scratch/pending-deletions"
              kubectl -n "$namespace" delete deployments.apps,statefulsets.apps,daemonsets.apps -l "$cleanup_selector" --ignore-not-found=true --cascade=foreground --wait=false
              kubectl -n "$namespace" delete replicasets.apps,jobs.batch,pods -l "$cleanup_selector" --ignore-not-found=true --wait=false
              kubectl -n "$namespace" delete services,configmaps,secrets,networkpolicies.networking.k8s.io -l "$cleanup_selector" --ignore-not-found=true --wait=false
              {{- if dig "enabled" true (default dict (dig "routing" dict (default dict .Values.rbac))) }}
              kubectl -n "$namespace" get ingresses.networking.k8s.io -l "$cleanup_selector" -o name >> "$scratch/pending-deletions"
              kubectl -n "$namespace" delete ingresses.networking.k8s.io -l "$cleanup_selector" --ignore-not-found=true --wait=false
              if ! gateway_resources="$(kubectl api-resources --api-group gateway.networking.k8s.io --no-headers 2>"$scratch/discovery-error")"; then
                cat "$scratch/discovery-error" >&2
                echo "Refusing cleanup: Gateway API discovery failed." >&2
                exit 1
              fi
              if printf '%s\n' "$gateway_resources" | awk '{print $1}' | grep -qx 'httproutes'; then
                kubectl -n "$namespace" get httproutes.gateway.networking.k8s.io -l "$cleanup_selector" -o name >> "$scratch/pending-deletions"
                kubectl -n "$namespace" delete httproutes.gateway.networking.k8s.io -l "$cleanup_selector" --ignore-not-found=true --wait=false
              fi
              if printf '%s\n' "$gateway_resources" | awk '{print $1}' | grep -qx 'gateways'; then
                kubectl -n "$namespace" get gateways.gateway.networking.k8s.io -l "$cleanup_selector" -o name >> "$scratch/pending-deletions"
                kubectl -n "$namespace" delete gateways.gateway.networking.k8s.io -l "$cleanup_selector" --ignore-not-found=true --wait=false
              fi
              if ! gke_resources="$(kubectl api-resources --api-group networking.gke.io --no-headers 2>"$scratch/discovery-error")"; then
                cat "$scratch/discovery-error" >&2
                echo "Refusing cleanup: GKE networking API discovery failed." >&2
                exit 1
              fi
              if printf '%s\n' "$gke_resources" | awk '{print $1}' | grep -qx 'healthcheckpolicies'; then
                kubectl -n "$namespace" get healthcheckpolicies.networking.gke.io -l "$cleanup_selector" -o name >> "$scratch/pending-deletions"
                kubectl -n "$namespace" delete healthcheckpolicies.networking.gke.io -l "$cleanup_selector" --ignore-not-found=true --wait=false
              fi
              if ! azure_resources="$(kubectl api-resources --api-group alb.networking.azure.io --no-headers 2>"$scratch/discovery-error")"; then
                cat "$scratch/discovery-error" >&2
                echo "Refusing cleanup: Azure networking API discovery failed." >&2
                exit 1
              fi
              if printf '%s\n' "$azure_resources" | awk '{print $1}' | grep -qx 'healthcheckpolicies'; then
                kubectl -n "$namespace" get healthcheckpolicies.alb.networking.azure.io -l "$cleanup_selector" -o name >> "$scratch/pending-deletions"
                kubectl -n "$namespace" delete healthcheckpolicies.alb.networking.azure.io -l "$cleanup_selector" --ignore-not-found=true --wait=false
              fi
              {{- end }}
              done
              {{- $sandboxNamespace := dig "namespace" "" (default dict .Values.sandbox) }}
              {{- if and $sandboxIds $sandboxNamespace (ne $sandboxNamespace .Release.Namespace) }}

              # Sandbox pods run in their own namespace, where the Operator also wrote
              # one NetworkPolicy per internet sandbox. Remove the ones this deployment owns.
              sandbox_namespace={{ $sandboxNamespace | quote }}
              for cleanup_selector in $selectors; do
                if ! kubectl -n "$sandbox_namespace" delete networkpolicies.networking.k8s.io -l "$cleanup_selector" --ignore-not-found=true --wait=false; then
                  echo "Refusing cleanup: cannot delete NetworkPolicies in sandbox namespace $sandbox_namespace." >&2
                  exit 1
                fi
              done
              {{- end }}

              sort -u "$scratch/env-secrets" -o "$scratch/env-secrets"
              while IFS="$(printf '\t')" read -r secret_name resource_id; do
                [ -n "$secret_name" ] || continue
                if ! resource_exists "secret/$secret_name"; then
                  continue
                fi
                secret_managed_by="$(kubectl -n "$namespace" get secret "$secret_name" -o jsonpath='{.metadata.labels.managed-by}')"
                secret_resource_id="$(kubectl -n "$namespace" get secret "$secret_name" -o jsonpath='{.metadata.labels.resource-id}')"
                if [ "$secret_managed_by" = runtime ] && [ "$secret_resource_id" = "$resource_id" ]; then
                  printf 'secret/%s\n' "$secret_name" >> "$scratch/pending-deletions"
                  kubectl -n "$namespace" delete secret "$secret_name" --ignore-not-found=true --wait=false
                fi
              done < "$scratch/env-secrets"

              sort -u "$scratch/registry-secrets" -o "$scratch/registry-secrets"
              while IFS="$(printf '\t')" read -r secret_name workload_name; do
                [ -n "$secret_name" ] || continue
                if ! resource_exists "secret/$secret_name"; then
                  continue
                fi
                secret_type="$(kubectl -n "$namespace" get secret "$secret_name" -o jsonpath='{.type}')"
                if [ "$secret_name" = "$workload_name-registry" ] && [ "$secret_type" = kubernetes.io/dockerconfigjson ]; then
                  printf 'secret/%s\n' "$secret_name" >> "$scratch/pending-deletions"
                  kubectl -n "$namespace" delete secret "$secret_name" --ignore-not-found=true --wait=false
                fi
              done < "$scratch/registry-secrets"

              {{- if dig "deletePersistentVolumeClaims" false $cleanup }}
              for cleanup_selector in $selectors; do
                kubectl -n "$namespace" get persistentvolumeclaims -l "$cleanup_selector" -o name >> "$scratch/pending-deletions"
                kubectl -n "$namespace" delete persistentvolumeclaims -l "$cleanup_selector" --ignore-not-found=true --wait=false
              done
              sort -u "$scratch/pvcs" -o "$scratch/pvcs"
              if ! kubectl -n "$namespace" get persistentvolumeclaims -o name >"$scratch/all-pvcs" 2>"$scratch/list-error"; then
                cat "$scratch/list-error" >&2
                echo "Refusing cleanup: cannot list PersistentVolumeClaims." >&2
                exit 1
              fi
              while IFS="$(printf '\t')" read -r claim_name workload_name; do
                [ -n "$claim_name" ] || continue
                while IFS= read -r pvc; do
                  [ -n "$pvc" ] || continue
                  pvc_name="${pvc#*/}"
                  prefix="$claim_name-$workload_name-"
                  case "$pvc_name" in
                    "$prefix"*)
                      ordinal="${pvc_name#"$prefix"}"
                      case "$ordinal" in
                        ''|*[!0-9]*) ;;
                        *)
                          printf '%s\n' "$pvc" >> "$scratch/pending-deletions"
                          kubectl -n "$namespace" delete "$pvc" --ignore-not-found=true --wait=false
                          ;;
                      esac
                      ;;
                  esac
                done < "$scratch/all-pvcs"
              done < "$scratch/pvcs"
              {{- else }}
              echo "Preserving runtime PersistentVolumeClaims. Set runtime.cleanup.onUninstall.deletePersistentVolumeClaims=true to delete them."
              {{- end }}
              sort -u "$scratch/pending-deletions" -o "$scratch/pending-deletions"
              attempts=0
              while true; do
                remaining=false
                while IFS= read -r object; do
                  [ -n "$object" ] || continue
                  if resource_exists "$object"; then
                    remaining=true
                  fi
                done < "$scratch/pending-deletions"
                [ "$remaining" = false ] && break
                attempts=$((attempts + 1))
                if [ "$attempts" -ge 75 ]; then
                  echo "Runtime Pods or PersistentVolumeClaims were not deleted within 75 seconds." >&2
                  exit 1
                fi
                sleep 1
              done
              trap - EXIT
{{- end }}
"#
    .to_string()
}

/// The operator Deployment. With a sandbox in the stack the operator also learns the address of
/// its own Service, which is where application pods reach the session broker it serves.
fn deployment_tpl(sandbox_broker: bool) -> String {
    let template = deployment_base_tpl();
    if !sandbox_broker {
        return template;
    }
    let anchor = "            - name: OTLP_HOST\n              value: {{ .Values.runtime.api.bindHost | quote }}\n";
    let broker = format!(
        "            - name: {}\n              value: {{{{ printf \"http://%s.%s.svc:%d\" (include \"deployment.fullname\" .) .Release.Namespace (int .Values.runtime.api.port) | quote }}}}\n",
        alien_core::ENV_ALIEN_SANDBOX_BROKER_URL
    );
    let placement = format!(
        "            - name: {}\n              value: {{{{ include \"deployment.sandboxRuntimeClassName\" . | quote }}}}\n            - name: {}\n              value: {{{{ toJson (default dict .Values.sandbox.nodeSelector) | quote }}}}\n            - name: {}\n              value: {{{{ toJson (default list .Values.sandbox.tolerations) | quote }}}}\n            - name: {}\n              value: {{{{ ternary 2 .Values.sandbox.warmPoolSize (kindIs \"invalid\" .Values.sandbox.warmPoolSize) | int | toString | quote }}}}\n",
        alien_core::ENV_ALIEN_SANDBOX_RUNTIME_CLASS,
        alien_core::ENV_ALIEN_SANDBOX_NODE_SELECTOR,
        alien_core::ENV_ALIEN_SANDBOX_TOLERATIONS,
        alien_core::ENV_ALIEN_SANDBOX_WARM_POOL_SIZE
    );
    let dns = format!(
        "            - name: {}\n              value: {{{{ join \",\" (default list (dig \"clusterDNS\" (list) (default dict .Values.sandbox))) | quote }}}}\n",
        alien_core::ENV_ALIEN_SANDBOX_CLUSTER_DNS
    );
    // The Operator's own Service: a sandbox pod proves its NetworkPolicy is enforced by finding
    // the Service's ClusterIP unreachable. The ClusterIP is read from the Service by the Operator
    // (a chart cannot know it at render time, and Argo CD renders without lookups), and stays
    // fixed while the Service exists, where the Operator pod's own address moves on reschedule.
    let operator_address = format!(
        "            - name: {}\n              value: {{{{ printf \"%s:%d\" (include \"deployment.fullname\" .) (int .Values.runtime.api.port) | quote }}}}\n",
        alien_core::ENV_ALIEN_SANDBOX_OPERATOR_SERVICE
    );
    // Set only when the administrator chose a namespace, so an unset value renders exactly the
    // Deployment it always has.
    let sandbox_namespace = format!(
        "{{{{- $sandboxNamespace := dig \"namespace\" \"\" (default dict .Values.sandbox) }}}}\n{{{{- if $sandboxNamespace }}}}\n            - name: {}\n              value: {{{{ $sandboxNamespace | quote }}}}\n{{{{- end }}}}\n",
        alien_core::ENV_ALIEN_SANDBOX_NAMESPACE
    );
    let broker = format!("{broker}{placement}{dns}{operator_address}{sandbox_namespace}");
    assert!(
        template.contains(anchor),
        "the operator Deployment template sets OTLP_HOST"
    );
    template.replacen(anchor, &format!("{anchor}{broker}"), 1)
}

fn deployment_base_tpl() -> String {
    r#"{{- include "deployment.validateRuntimeIdentity" . -}}
apiVersion: apps/v1
kind: Deployment
metadata:
  name: {{ include "deployment.fullname" . }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
    # The runtime cleanup hook accepts this as proof of ownership when the
    # chart is rendered by a GitOps tool that adds no Helm annotations.
    alien.dev/helm-release: {{ .Release.Name | quote }}
spec:
  replicas: {{ .Values.runtime.replicas }}
  # The operator holds an exclusive lock on its persistent state directory.
  strategy:
    type: Recreate
    rollingUpdate: null
  selector:
    matchLabels:
      app.kubernetes.io/name: {{ include "deployment.name" . }}
      app.kubernetes.io/instance: {{ .Release.Name }}
  template:
    metadata:
      labels:
        app.kubernetes.io/name: {{ include "deployment.name" . }}
        app.kubernetes.io/instance: {{ .Release.Name }}
        app.kubernetes.io/managed-by: {{ .Release.Service }}
        alien.dev/log-collector-exclude: "true"
        {{- with .Values.runtime.podLabels }}
        {{- toYaml . | nindent 8 }}
        {{- end }}
      annotations:
        checksum/management-credential: {{ toJson (dict "token" .Values.management.token "enrollmentCode" .Values.management.enrollmentCode "enrollmentCodeSecret" (default dict .Values.management.enrollmentCodeSecret)) | sha256sum | quote }}
        checksum/pod-log-scope: {{ toJson .Values.logCollector.scope | sha256sum | quote }}
        {{- with .Values.runtime.podAnnotations }}
        {{- toYaml . | nindent 8 }}
        {{- end }}
    spec:
      serviceAccountName: {{ include "deployment.managerServiceAccountName" . }}
      automountServiceAccountToken: {{ .Values.runtime.automountServiceAccountToken }}
      securityContext:
        {{- toYaml .Values.runtime.security.podSecurityContext | nindent 8 }}
      {{- $pullWithToken := dig "pullWithManagementToken" false .Values.runtime.image }}
      {{- if or .Values.runtime.imagePullSecrets $pullWithToken }}
      imagePullSecrets:
        {{- with .Values.runtime.imagePullSecrets }}
        {{- toYaml . | nindent 8 }}
        {{- end }}
        {{- if and $pullWithToken (or .Values.management.token .Values.management.enrollmentCode) }}
        - name: {{ include "deployment.bootstrapPullSecretName" . }}
        {{- end }}
        {{- if $pullWithToken }}
        - name: {{ include "deployment.registrySecretName" . }}
        {{- end }}
      {{- end }}
      {{- with .Values.runtime.scheduling.nodeSelector }}
      nodeSelector:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- with .Values.runtime.scheduling.tolerations }}
      tolerations:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- with .Values.runtime.scheduling.affinity }}
      affinity:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- with .Values.runtime.scheduling.topologySpreadConstraints }}
      topologySpreadConstraints:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- if .Values.runtime.scheduling.priorityClassName }}
      priorityClassName: {{ .Values.runtime.scheduling.priorityClassName | quote }}
      {{- end }}
      {{- if .Values.runtime.scheduling.runtimeClassName }}
      runtimeClassName: {{ .Values.runtime.scheduling.runtimeClassName | quote }}
      {{- end }}
      containers:
        - name: operator
          image: {{ include "deployment.image" (dict "root" $ "repository" .Values.runtime.image.repository "tag" (include "deployment.operatorTag" $) "digest" (dig "digest" "" .Values.runtime.image)) | quote }}
          imagePullPolicy: {{ .Values.runtime.image.pullPolicy }}
          securityContext:
            {{- toYaml .Values.runtime.security.containerSecurityContext | nindent 12 }}
          env:
            - name: PLATFORM
              value: kubernetes
            {{- if .Values.basePlatform }}
            - name: OPERATOR_BASE_PLATFORM
              value: {{ .Values.basePlatform | quote }}
            {{- end }}
            {{- $priorityClasses := include "deployment.priorityClassMap" . }}
            {{- if ne $priorityClasses "{}" }}
            - name: ALIEN_KUBERNETES_PRIORITY_CLASSES
              value: {{ $priorityClasses | quote }}
            {{- end }}
            {{- if and (eq .Values.basePlatform "aws") .Values.basePlatformConfig.aws.region }}
            - name: AWS_REGION
              value: {{ .Values.basePlatformConfig.aws.region | quote }}
            {{- end }}
            {{- if and (eq .Values.basePlatform "gcp") .Values.basePlatformConfig.gcp.projectId }}
            - name: GCP_PROJECT_ID
              value: {{ .Values.basePlatformConfig.gcp.projectId | quote }}
            - name: GOOGLE_CLOUD_PROJECT
              value: {{ .Values.basePlatformConfig.gcp.projectId | quote }}
            {{- end }}
            {{- if and (eq .Values.basePlatform "gcp") .Values.basePlatformConfig.gcp.region }}
            - name: GCP_REGION
              value: {{ .Values.basePlatformConfig.gcp.region | quote }}
            {{- end }}
            {{- if and (eq .Values.basePlatform "azure") .Values.basePlatformConfig.azure.subscriptionId }}
            - name: AZURE_SUBSCRIPTION_ID
              value: {{ .Values.basePlatformConfig.azure.subscriptionId | quote }}
            {{- end }}
            {{- if and (eq .Values.basePlatform "azure") .Values.basePlatformConfig.azure.tenantId }}
            - name: AZURE_TENANT_ID
              value: {{ .Values.basePlatformConfig.azure.tenantId | quote }}
            {{- end }}
            {{- if and (eq .Values.basePlatform "azure") .Values.basePlatformConfig.azure.location }}
            - name: AZURE_REGION
              value: {{ .Values.basePlatformConfig.azure.location | quote }}
            {{- end }}
            {{- if dig "enabled" false (default dict .Values.airgapped) }}
            {{- if not .Values.management.deploymentId }}
              {{- fail "airgapped.enabled needs management.deploymentId (from the bundle)" }}
            {{- end }}
            - name: AIRGAP_TARGET_SECRET
              value: {{ printf "%s-airgap-target" (include "deployment.fullname" .) | quote }}
            - name: AIRGAP_STATUS_SECRET
              value: {{ printf "%s-airgap-status" (include "deployment.fullname" .) | quote }}
            {{- else }}
            - name: SYNC_URL
              value: {{ include "deployment.managementUrl" . | quote }}
            {{- end }}
            - name: OPERATOR_NAME
              value: {{ .Values.management.name | quote }}
            - name: OPERATOR_RESOURCE_PREFIX
              value: {{ include "deployment.serviceAccountPrefix" . | quote }}
            {{- if .Values.management.setupItem }}
            - name: OPERATOR_SETUP_ITEM
              value: {{ .Values.management.setupItem | quote }}
            {{- end }}
            {{- if .Values.management.deploymentId }}
            - name: DEPLOYMENT_ID
              value: {{ .Values.management.deploymentId | quote }}
            {{- end }}
            - name: ALIEN_RUNTIME_DEPLOYMENT_LABEL_KEY
              value: {{ default "alien.dev/deployment" .Values.logCollector.scope.deploymentLabelKey | quote }}
            - name: ALIEN_RUNTIME_DEPLOYMENT_LABEL_VALUE
              value: {{ include "deployment.runtimeLabelValue" . | quote }}
            {{- if .Values.logCollector.scope.legacyDeploymentLabelKey }}
            - name: ALIEN_RUNTIME_LEGACY_DEPLOYMENT_LABEL_KEY
              value: {{ .Values.logCollector.scope.legacyDeploymentLabelKey | quote }}
            {{- end }}
            - name: KUBERNETES_NAMESPACE
              value: {{ .Release.Namespace | quote }}
            - name: OPERATOR_SETUP_METHOD
              value: "helm"
            - name: OPERATOR_HELM_RELEASE
              value: {{ .Release.Name | quote }}
            {{- with .Chart.Annotations }}
            {{- if index . "setup.alien.dev/fingerprint" }}
            - name: OPERATOR_SETUP_RELEASE_FILE
              value: /etc/deployment/config/setup-release-id
            - name: OPERATOR_SETUP_FINGERPRINT_FILE
              value: /etc/deployment/config/setup-fingerprint
            - name: OPERATOR_SETUP_TARGET
              value: {{ index . "setup.alien.dev/target" | quote }}
            - name: OPERATOR_SETUP_FINGERPRINT
              value: {{ index . "setup.alien.dev/fingerprint" | quote }}
            - name: OPERATOR_SETUP_FINGERPRINT_VERSION
              value: {{ index . "setup.alien.dev/fingerprint-version" | quote }}
            {{- end }}
            {{- end }}
            - name: DATA_DIR
              value: {{ .Values.runtime.data.mountPath | quote }}
            - name: OPERATOR_DATA_PERSISTENT
              value: {{ .Values.runtime.data.persistence.enabled | quote }}
            {{- if not (dig "enabled" false (default dict .Values.airgapped)) }}
            {{- if or .Values.management.enrollmentCode (include "deployment.enrollmentCodeSecretName" .) }}
            - name: OPERATOR_ENROLLMENT_CODE_FILE
              value: /etc/deployment/secrets/enrollment-code
            - name: ALIEN_MANAGER_AUDIENCE
              value: {{ .Values.management.audience | quote }}
            {{- else if or .Values.management.token (dig "name" "" (default dict .Values.management.existingSecret)) }}
            - name: SYNC_TOKEN_FILE
              value: /etc/deployment/secrets/sync-token
            {{- end }}
            {{- end }}
            {{- if dig "pullWithManagementToken" false .Values.runtime.image }}
            - name: OPERATOR_REGISTRY_SECRET
              value: {{ include "deployment.registrySecretName" . | quote }}
            {{- end }}
            - name: OPERATOR_OWNED_SECRET
              value: {{ include "deployment.operatorSecretName" . | quote }}
            - name: OPERATOR_OWNED_SECRET_KEYS
              value: {{ include "deployment.operatorSecretKeys" . | quote }}
            - name: OPERATOR_MIGRATION_SECRET
              value: {{ include "deployment.migrationSecretName" . | quote }}
            - name: STACK_SETTINGS_FILE
              value: /etc/deployment/config/stack-settings.json
            {{- if .Values.inputValues }}
            - name: STACK_INPUT_VALUES_FILE
              value: /etc/deployment/input-values/input-values.json
            {{- end }}
            - name: PUBLIC_ENDPOINTS_FILE
              value: /etc/deployment/config/public-endpoints.json
            {{- if or (ne (include "deployment.infrastructure" .) "{}") .Values.infrastructureExistingSecret }}
            - name: EXTERNAL_BINDINGS_FILE
              value: /etc/deployment/secrets/external-bindings.json
            {{- end }}
            {{- if ne (include "deployment.chartDefaultBindings" .) "{}" }}
            - name: CHART_DEFAULT_BINDINGS
              value: {{ include "deployment.chartDefaultBindings" . | quote }}
            {{- end }}
            {{- with (default dict .Values.global).imageRegistry }}
            - name: IMAGE_REGISTRY
              value: {{ . | quote }}
            {{- end }}
            {{- if .Values.runtime.imagePullSecrets }}
            {{- $pullSecretNames := list }}
            {{- range .Values.runtime.imagePullSecrets }}
            {{- $pullSecretNames = append $pullSecretNames .name }}
            {{- end }}
            - name: IMAGE_PULL_SECRETS
              value: {{ join "," $pullSecretNames | quote }}
            {{- end }}
            - name: SYNC_INTERVAL
              value: "30"
            {{- if and (dig "selfUpdate" false .Values.runtime.image) (not (dig "digest" "" .Values.runtime.image)) }}
            - name: OPERATOR_SELF_UPDATE_DEPLOYMENT
              value: {{ include "deployment.fullname" . | quote }}
            {{- end }}
            - name: OTLP_PORT
              value: {{ .Values.runtime.api.port | quote }}
            - name: OTLP_HOST
              value: {{ .Values.runtime.api.bindHost | quote }}
            {{- if and .Values.logCollector.enabled (eq (default "nodeAgent" .Values.logCollector.mode) "podApi") (not (dig "enabled" false (default dict .Values.remoteOperator))) }}
            {{- $podLabelKey := .Values.logCollector.scope.podLabelKey }}
            {{- $podLabelValue := .Values.logCollector.scope.podLabelValue }}
            {{- if ne (empty $podLabelKey) (empty $podLabelValue) }}
              {{- fail "logCollector.scope.podLabelKey and podLabelValue must be set together" }}
            {{- end }}
            - name: OPERATOR_POD_LOG_LABEL_KEY
              value: {{ default .Values.logCollector.scope.deploymentLabelKey $podLabelKey | quote }}
            - name: OPERATOR_POD_LOG_LABEL_VALUE
              value: {{ default (include "deployment.serviceAccountPrefix" .) $podLabelValue | quote }}
            - name: OPERATOR_POD_LOG_LEGACY_DAEMONSET
              value: {{ include "deployment.logCollectorName" . | quote }}
            - name: OPERATOR_POD_LOG_REPLACEMENT_DAEMONSET
              value: {{ include "deployment.logCollectorDaemonSetName" . | quote }}
            - name: OPERATOR_POD_LOG_MAX_STREAMS
              value: {{ default 32 .Values.logCollector.maxStreams | quote }}
            {{- end }}
          ports:
            - name: otlp
              containerPort: {{ .Values.runtime.api.port }}
          {{- if .Values.runtime.probes.liveness.enabled }}
          livenessProbe:
            httpGet:
              path: {{ .Values.runtime.probes.liveness.path | quote }}
              port: otlp
            initialDelaySeconds: {{ .Values.runtime.probes.liveness.initialDelaySeconds }}
            periodSeconds: {{ .Values.runtime.probes.liveness.periodSeconds }}
            timeoutSeconds: {{ .Values.runtime.probes.liveness.timeoutSeconds }}
            failureThreshold: {{ .Values.runtime.probes.liveness.failureThreshold }}
          {{- end }}
          {{- if .Values.runtime.probes.readiness.enabled }}
          readinessProbe:
            httpGet:
              path: {{ .Values.runtime.probes.readiness.path | quote }}
              port: otlp
            initialDelaySeconds: {{ .Values.runtime.probes.readiness.initialDelaySeconds }}
            periodSeconds: {{ .Values.runtime.probes.readiness.periodSeconds }}
            timeoutSeconds: {{ .Values.runtime.probes.readiness.timeoutSeconds }}
            failureThreshold: {{ .Values.runtime.probes.readiness.failureThreshold }}
          {{- end }}
          volumeMounts:
            - name: config
              mountPath: /etc/deployment/config
              readOnly: true
            {{- if .Values.inputValues }}
            - name: input-values
              mountPath: /etc/deployment/input-values
              readOnly: true
            {{- end }}
            - name: management-token
              mountPath: /etc/deployment/secrets/{{ include "deployment.managementCredentialFile" . }}
              subPath: {{ include "deployment.managementCredentialFile" . }}
              readOnly: true
            {{- if or (ne (include "deployment.infrastructure" .) "{}") .Values.infrastructureExistingSecret }}
            - name: external-bindings
              mountPath: /etc/deployment/secrets/external-bindings.json
              subPath: external-bindings.json
              readOnly: true
            {{- end }}
            {{- if .Values.runtime.tmp.enabled }}
            - name: tmp
              mountPath: /tmp
            {{- end }}
            - name: runtime-data
              mountPath: {{ .Values.runtime.data.mountPath | quote }}
          resources:
            {{- toYaml .Values.runtime.resources | nindent 12 }}
      volumes:
        - name: config
          configMap:
            name: {{ include "deployment.fullname" . }}
        {{- if .Values.inputValues }}
        - name: input-values
          secret:
            secretName: {{ include "deployment.fullname" . }}
            items:
              - key: input-values.json
                path: input-values.json
            defaultMode: 384
        {{- end }}
        - name: management-token
          secret:
            secretName: {{ include "deployment.managementSecretName" . }}
            items:
              - key: {{ include "deployment.managementSecretTokenKey" . }}
                path: {{ include "deployment.managementCredentialFile" . }}
            defaultMode: 384
        {{- if or (ne (include "deployment.infrastructure" .) "{}") .Values.infrastructureExistingSecret }}
        - name: external-bindings
          secret:
            secretName: {{ default (include "deployment.fullname" .) .Values.infrastructureExistingSecret }}
            items:
              - key: external-bindings.json
                path: external-bindings.json
            defaultMode: 384
        {{- end }}
        {{- if .Values.runtime.tmp.enabled }}
        - name: tmp
          emptyDir:
            sizeLimit: {{ .Values.runtime.tmp.sizeLimit | quote }}
        {{- end }}
        - name: runtime-data
          {{- if .Values.runtime.data.persistence.enabled }}
          persistentVolumeClaim:
            claimName: {{ default (printf "%s-runtime-data" (include "deployment.fullname" .)) .Values.runtime.data.persistence.existingClaim }}
          {{- else }}
          emptyDir: {}
          {{- end }}
"#
    .to_string()
}

/// The operator Service. Rendered unconditionally when the stack has a sandbox, because
/// application pods reach the session broker through it.
fn service_tpl(sandbox_broker: bool) -> String {
    let condition = if sandbox_broker {
        "true"
    } else {
        r#"or .Values.runtime.api.enabled (and .Values.logCollector.enabled (eq (default "nodeAgent" .Values.logCollector.mode) "nodeAgent") (not (dig "enabled" false (default dict .Values.remoteOperator))))"#
    };
    format!("{{{{- if {condition} }}}}\n{}", service_body_tpl())
}

fn service_body_tpl() -> &'static str {
    r#"apiVersion: v1
kind: Service
metadata:
  name: {{ include "deployment.fullname" . }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
spec:
  type: {{ .Values.runtime.api.service.type }}
  selector:
    app.kubernetes.io/name: {{ include "deployment.name" . }}
    app.kubernetes.io/instance: {{ .Release.Name }}
  ports:
    - name: http
      port: {{ .Values.runtime.api.port }}
      targetPort: otlp
{{- end }}
"#
}

fn whitelabeled_log_collector_serviceaccount_tpl() -> String {
    r#"{{- if and .Values.logCollector.enabled (eq (default "nodeAgent" .Values.logCollector.mode) "nodeAgent") (not (dig "enabled" false (default dict .Values.remoteOperator))) }}
apiVersion: v1
kind: ServiceAccount
metadata:
  name: {{ include "deployment.logCollectorName" . }}
  labels:
    {{- include "deployment.logCollectorLabels" . | nindent 4 }}
    app.kubernetes.io/component: log-collector
automountServiceAccountToken: true
{{- with default $.Values.runtime.imagePullSecrets $.Values.logCollector.imagePullSecrets }}
imagePullSecrets:
  {{- toYaml . | nindent 2 }}
{{- end }}
{{- end }}
"#
    .to_string()
}

fn whitelabeled_log_collector_role_tpl() -> String {
    r#"{{- if and .Values.logCollector.enabled (eq (default "nodeAgent" .Values.logCollector.mode) "nodeAgent") (not (dig "enabled" false (default dict .Values.remoteOperator))) }}
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: {{ include "deployment.logCollectorName" . }}
  labels:
    {{- include "deployment.logCollectorLabels" . | nindent 4 }}
    app.kubernetes.io/component: log-collector
rules:
  - apiGroups: [""]
    resources: ["pods"]
    verbs: ["get", "list", "watch"]
{{- end }}
"#
    .to_string()
}

fn whitelabeled_log_collector_rolebinding_tpl() -> String {
    r#"{{- if and .Values.logCollector.enabled (eq (default "nodeAgent" .Values.logCollector.mode) "nodeAgent") (not (dig "enabled" false (default dict .Values.remoteOperator))) }}
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: {{ include "deployment.logCollectorName" . }}
  labels:
    {{- include "deployment.logCollectorLabels" . | nindent 4 }}
    app.kubernetes.io/component: log-collector
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: {{ include "deployment.logCollectorName" . }}
subjects:
  - kind: ServiceAccount
    name: {{ include "deployment.logCollectorName" . }}
    namespace: {{ .Release.Namespace }}
{{- end }}
"#
    .to_string()
}

fn whitelabeled_log_collector_configmap_tpl() -> String {
    r#"{{- if and .Values.logCollector.enabled (eq (default "nodeAgent" .Values.logCollector.mode) "nodeAgent") (not (dig "enabled" false (default dict .Values.remoteOperator))) }}
{{- $podLabelKey := .Values.logCollector.scope.podLabelKey -}}
{{- $podLabelValue := .Values.logCollector.scope.podLabelValue -}}
{{- if ne (empty $podLabelKey) (empty $podLabelValue) -}}
  {{- fail "logCollector.scope.podLabelKey and podLabelValue must be set together" -}}
{{- end -}}
{{- $logLabelKey := default .Values.logCollector.scope.deploymentLabelKey $podLabelKey -}}
{{- $logLabelValue := default (include "deployment.serviceAccountPrefix" .) $podLabelValue -}}
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ include "deployment.logCollectorName" . }}
  labels:
    {{- include "deployment.logCollectorLabels" . | nindent 4 }}
    app.kubernetes.io/component: log-collector
data:
  collector.conf: |
    [SERVICE]
        Flush        2
        Log_Level    info
        Parsers_File parsers.conf
        storage.path /buffers
        storage.sync normal
        storage.backlog.mem_limit 64M

    [INPUT]
        Name              tail
        # The Kubernetes filter parses the /var/log/containers symlink filename.
        Path              /var/log/containers/*_{{ .Release.Namespace }}_*.log
        Path_Key          filename
        multiline.parser  docker, cri
        Tag               kube.*
        DB                /buffers/{{ include "deployment.logCollectorName" . }}.db
        Mem_Buf_Limit     64MB
        Skip_Long_Lines   On
        Read_from_Head    On
        Refresh_Interval  5
        storage.type      filesystem

    [FILTER]
        Name                kubernetes
        Match               kube.*
        Merge_Log           Off
        Keep_Log            On
        Labels              On
        Annotations         Off

    [FILTER]
        Name                grep
        Match               kube.*
        Exclude             $kubernetes['labels']['alien.dev/log-collector-exclude'] ^true$

    [FILTER]
        Name                grep
        Match               kube.*
        Regex               $kubernetes['labels']['{{ $logLabelKey }}'] ^{{ $logLabelValue | regexQuoteMeta }}$

    [OUTPUT]
        Name          http
        Match         kube.*
        Host          {{ include "deployment.fullname" . }}.{{ .Release.Namespace }}.svc.cluster.local
        Port          {{ .Values.runtime.api.port }}
        URI           /internal/logs
        Format        json
        Json_Date_Key observed_at
        Header        Authorization Bearer ${COLLECTOR_TOKEN}

  parsers.conf: |
    [PARSER]
        Name        cri
        Format      regex
        Regex       ^(?<time>[^ ]+) (?<stream>stdout|stderr) (?<logtag>[^ ]*) (?<log>.*)$
        Time_Key    time
        Time_Format %Y-%m-%dT%H:%M:%S.%L%z
{{- end }}
"#
    .to_string()
}

fn whitelabeled_log_collector_daemonset_tpl() -> String {
    r#"{{- if and .Values.logCollector.enabled (eq (default "nodeAgent" .Values.logCollector.mode) "nodeAgent") (not (dig "enabled" false (default dict .Values.remoteOperator))) }}
apiVersion: apps/v1
kind: DaemonSet
metadata:
  name: {{ include "deployment.logCollectorDaemonSetName" . }}
  labels:
    {{- include "deployment.logCollectorLabels" . | nindent 4 }}
    app.kubernetes.io/component: log-collector
spec:
  selector:
    matchLabels:
      app.kubernetes.io/name: {{ include "deployment.logCollectorNameLabel" . }}
      app.kubernetes.io/instance: {{ .Release.Name }}
      app.kubernetes.io/component: log-collector
  template:
    metadata:
      labels:
        app.kubernetes.io/name: {{ include "deployment.logCollectorNameLabel" . }}
        app.kubernetes.io/instance: {{ .Release.Name }}
        app.kubernetes.io/managed-by: {{ .Release.Service }}
        app.kubernetes.io/component: log-collector
        alien.dev/log-collector-exclude: "true"
      annotations:
        checksum/collector-scope: {{ toJson .Values.logCollector.scope | sha256sum | quote }}
    spec:
      serviceAccountName: {{ include "deployment.logCollectorName" . }}
      {{- with default $.Values.runtime.imagePullSecrets $.Values.logCollector.imagePullSecrets }}
      imagePullSecrets:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      tolerations:
        - operator: Exists
      securityContext:
        seccompProfile:
          type: RuntimeDefault
      containers:
        - name: collector
          image: {{ include "deployment.image" (dict "root" $ "repository" .Values.logCollector.image.repository "tag" .Values.logCollector.image.tag "digest" (dig "digest" "" .Values.logCollector.image)) | quote }}
          imagePullPolicy: {{ .Values.logCollector.image.pullPolicy }}
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities:
              drop: [ALL]
          args:
            - -c
            - /collector/etc/collector.conf
          env:
            - name: COLLECTOR_TOKEN
              valueFrom:
                secretKeyRef:
                  name: {{ include "deployment.operatorSecretName" . }}
                  key: collector-token
          volumeMounts:
            - name: config
              mountPath: /collector/etc
              readOnly: true
            - name: varlog
              mountPath: /var/log
              readOnly: true
            - name: dockercontainers
              mountPath: /var/lib/docker/containers
              readOnly: true
            - name: buffers
              mountPath: /buffers
          resources:
            {{- toYaml .Values.logCollector.resources | nindent 12 }}
      volumes:
        - name: config
          configMap:
            name: {{ include "deployment.logCollectorName" . }}
        - name: varlog
          hostPath:
            path: /var/log
            type: Directory
        # Docker-runtime clusters symlink pod logs to /var/lib/docker/containers;
        # mount it so fluent-bit can follow them. DirectoryOrCreate is harmless on
        # containerd nodes where the path doesn't exist.
        - name: dockercontainers
          hostPath:
            path: /var/lib/docker/containers
            type: DirectoryOrCreate
        - name: buffers
          emptyDir: {}
{{- end }}
"#
    .to_string()
}

fn pvc_tpl() -> String {
    r#"{{- if and .Values.runtime.data.persistence.enabled (not .Values.runtime.data.persistence.existingClaim) }}
{{- /*
  The identity claim binds only with a StorageClass: the cluster default, one the chart names, or one
  the chart creates. Without one the claim stays Pending and the Operator never starts, with no
  message. The check runs only on a fresh claim (an upgrade with a bound claim reads nothing) and only
  when `lookup` can list StorageClasses (it returns nothing under `helm template`). Helm cannot catch
  a refused lookup, so an installer without cluster-wide read access sets
  runtime.data.persistence.storageClassCheck=false.
*/ -}}
{{- $claimName := printf "%s-runtime-data" (include "deployment.fullname" .) -}}
{{- if .Values.runtime.data.persistence.storageClassCheck }}
{{- if not (lookup "v1" "PersistentVolumeClaim" .Release.Namespace $claimName) }}
{{- $bootstrapClass := dig "clusterBootstrap" "storageClass" "default" (dict) (.Values | toYaml | fromYaml) -}}
{{- $bootstrapEnabled := get $bootstrapClass "enabled" -}}
{{- $named := .Values.runtime.data.persistence.storageClassName -}}
{{- $classes := lookup "storage.k8s.io/v1" "StorageClass" "" "" -}}
{{- if hasKey $classes "items" }}
{{- $hasDefault := false -}}
{{- $hasNamed := false -}}
{{- range $classes.items }}
{{- $annotations := default dict .metadata.annotations -}}
{{- if or (eq (get $annotations "storageclass.kubernetes.io/is-default-class") "true") (eq (get $annotations "storageclass.beta.kubernetes.io/is-default-class") "true") }}{{ $hasDefault = true }}{{ end }}
{{- if eq .metadata.name $named }}{{ $hasNamed = true }}{{ end }}
{{- end }}
{{- if $named }}
{{- if and (not $hasNamed) (not (and $bootstrapEnabled (eq (get $bootstrapClass "name") $named))) }}
{{- fail (printf "runtime.data.persistence.storageClassName is %q, but this cluster has no StorageClass with that name, so the Operator's identity claim %s would stay Pending. Name a StorageClass that exists (kubectl get storageclass), or set clusterBootstrap.storageClass.default.enabled=true with that name and a provisioner so the chart creates it." $named $claimName) }}
{{- end }}
{{- else if and (not $hasDefault) (not $bootstrapEnabled) }}
{{- fail (printf "The cluster has no default StorageClass, so the Operator's identity claim %s would stay Pending and the Operator would never start. Set runtime.data.persistence.storageClassName to a StorageClass of this cluster (EKS Auto Mode: create one with provisioner ebs.csi.eks.amazonaws.com), set clusterBootstrap.storageClass.default.enabled=true with a name and provisioner so the chart creates one, set runtime.data.persistence.existingClaim, or set runtime.data.persistence.storageClassCheck=false to skip this check (needed when the claim binds to a pre-provisioned PersistentVolume that has no StorageClass)." $claimName) }}
{{- end }}
{{- end }}
{{- end }}
{{- end }}
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: {{ printf "%s-runtime-data" (include "deployment.fullname" .) }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
spec:
  accessModes:
    {{- toYaml .Values.runtime.data.persistence.accessModes | nindent 4 }}
  {{- if .Values.runtime.data.persistence.storageClassName }}
  storageClassName: {{ .Values.runtime.data.persistence.storageClassName | quote }}
  {{- end }}
  resources:
    requests:
      storage: {{ .Values.runtime.data.persistence.size | quote }}
{{- end }}
"#
    .to_string()
}

fn poddisruptionbudget_tpl() -> String {
    r#"{{- if .Values.runtime.pdb.enabled }}
apiVersion: policy/v1
kind: PodDisruptionBudget
metadata:
  name: {{ include "deployment.fullname" . }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
spec:
  {{- if hasKey .Values.runtime.pdb "maxUnavailable" }}
  maxUnavailable: {{ .Values.runtime.pdb.maxUnavailable }}
  {{- else }}
  minAvailable: {{ .Values.runtime.pdb.minAvailable }}
  {{- end }}
  selector:
    matchLabels:
      app.kubernetes.io/name: {{ include "deployment.name" . }}
      app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}
"#
    .to_string()
}

/// Optional PriorityClasses for clusters that have none. Admins who already have classes map
/// the levels to those instead and leave `create` off. Values stay well below the
/// system-cluster-critical range so these never compete with Kubernetes components.
fn priorityclass_tpl() -> String {
    r#"{{- if dig "workloadPriority" "create" false .Values.runtime }}
{{- $classes := include "deployment.priorityClassMap" . | fromJson }}
{{- $values := dict "critical" 1000000 "high" 100000 "normal" 0 "low" -100 }}
{{- range $level := list "critical" "high" "normal" "low" }}
{{- $configured := default dict $.Values.runtime.workloadPriority.classes }}
{{- $ownName := include "deployment.releaseScopedName" (dict "root" $ "suffix" (printf "-%s" $level)) }}
{{- /* Keep creating the class when an explicit mapping names this release's own class, otherwise Helm would delete a class workloads still use. */}}
{{- if or (not (get $configured $level)) (eq (get $configured $level) $ownName) }}
---
apiVersion: scheduling.k8s.io/v1
kind: PriorityClass
metadata:
  name: {{ get $classes $level }}
  labels:
    {{- include "deployment.labels" $ | nindent 4 }}
value: {{ get $values $level }}
globalDefault: false
description: {{ printf "Created by the %s Helm release for workloads declared with priority %s." $.Release.Name $level | quote }}
{{- end }}
{{- end }}
{{- end }}
"#
    .to_string()
}

fn networkpolicy_tpl() -> String {
    r#"{{- if .Values.runtime.networkPolicy.enabled }}
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "deployment.fullname" . }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
spec:
  podSelector:
    matchLabels:
      app.kubernetes.io/name: {{ include "deployment.name" . }}
      app.kubernetes.io/instance: {{ .Release.Name }}
  policyTypes:
    {{- if .Values.runtime.networkPolicy.ingress.enabled }}
    - Ingress
    {{- end }}
    {{- if .Values.runtime.networkPolicy.egress.enabled }}
    - Egress
    {{- end }}
  {{- if .Values.runtime.networkPolicy.ingress.enabled }}
  ingress:
{{- if eq (default "open" .Values.runtime.networkPolicy.mode) "restricted" }}
    # Pods of this release namespace: log collectors and linked workloads.
    - from:
        - podSelector: {}
      ports:
        - protocol: TCP
          port: {{ .Values.runtime.api.port }}
    {{- with .Values.runtime.networkPolicy.ingress.extraRules }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
    {{- else }}
    - {}
    {{- end }}
  {{- end }}
  {{- if .Values.runtime.networkPolicy.egress.enabled }}
  egress:
{{- if eq (default "open" .Values.runtime.networkPolicy.mode) "restricted" }}
{{- /* Values carried from an earlier chart (--reuse-values) may lack dns; same defaults as values.yaml. */}}
{{- $dns := default dict (dig "dns" dict .Values.runtime.networkPolicy) }}
    # Cluster DNS: the DNS Pods, and the DNS addresses on clusters whose resolver is not a
    # Pod in `dns.namespace` (EKS Auto Mode, node-local DNS).
    - to:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: {{ dig "namespace" "kube-system" $dns }}
          podSelector:
            matchLabels:
              {{- toYaml (dig "podLabels" (dict "k8s-app" "kube-dns") $dns) | nindent 14 }}
        {{- range (dig "clusterIPs" (list) $dns) }}
        - ipBlock:
            cidr: {{ . }}/{{ if contains ":" . }}128{{ else }}32{{ end }}
        {{- end }}
      ports:
        - protocol: UDP
          port: 53
        - protocol: TCP
          port: 53
    # The manager, the image registry, cloud APIs and the Kubernetes API server, then the
    # ports the bindings use (a database, a cache) and the manager's own port.
    {{- $ports := list }}
    {{- range (.Values.runtime.networkPolicy.egress.ports | default list) }}{{- $ports = append $ports (int .) }}{{- end }}
    {{- $managerUrl := urlParse (default "" (include "deployment.managementUrl" .)) }}
    {{- $managerPort := regexFind ":[0-9]+$" (default "" $managerUrl.host) }}
    {{- if $managerPort }}{{- $ports = append $ports (trimPrefix ":" $managerPort | int) }}
    {{- else if eq $managerUrl.scheme "http" }}{{- $ports = append $ports 80 }}
    {{- else if eq $managerUrl.scheme "https" }}{{- $ports = append $ports 443 }}{{- end }}
    {{- if $ports }}
    - ports:
        {{- range $ports | uniq }}
        - protocol: TCP
          port: {{ . }}
        {{- end }}
    {{- end }}
    {{- if eq (default "" .Values.basePlatform) "gcp" }}
    # GKE: the Operator's cloud credentials come from the metadata server
    # (metadata.google.internal, 169.254.169.254:80; 169.254.169.252:988 and 127.0.0.1:988
    # with the Workload Identity metadata server on dataplane v1).
    - to:
        - ipBlock:
            cidr: 169.254.169.254/32
      ports:
        - protocol: TCP
          port: 80
    - to:
        - ipBlock:
            cidr: 169.254.169.252/32
        - ipBlock:
            cidr: 127.0.0.1/32
      ports:
        - protocol: TCP
          port: 988
    {{- end }}
    {{- if eq (default "" .Values.basePlatform) "aws" }}
    # EKS Pod Identity: the Operator's cloud credentials come from the Pod Identity agent
    # on the node (AWS_CONTAINER_CREDENTIALS_FULL_URI, 169.254.170.23:80, fd00:ec2::23 on IPv6).
    - to:
        - ipBlock:
            cidr: 169.254.170.23/32
        - ipBlock:
            cidr: fd00:ec2::23/128
      ports:
        - protocol: TCP
          port: 80
    {{- end }}
    {{- with .Values.runtime.networkPolicy.egress.extraRules }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
    {{- else }}
    - {}
    {{- end }}
  {{- end }}
{{- end }}
"#
    .to_string()
}

fn cluster_bootstrap_tpl() -> String {
    r#"{{- $bootstrap := default dict .Values.clusterBootstrap -}}
{{- $storage := dig "storageClass" "default" dict $bootstrap -}}
{{- if dig "enabled" false $storage }}
{{- $storageName := required "clusterBootstrap.storageClass.default.name is required when enabled" $storage.name -}}
{{- $provisioner := required "clusterBootstrap.storageClass.default.provisioner is required when enabled" $storage.provisioner -}}
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata:
  name: {{ $storageName | quote }}
  annotations:
    storageclass.kubernetes.io/is-default-class: "true"
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
provisioner: {{ $provisioner | quote }}
{{ with $storage.parameters }}
parameters:
  {{ range $key, $value := . }}
  {{ $key }}: {{ $value | quote }}
  {{ end }}
{{ end }}
reclaimPolicy: Delete
volumeBindingMode: WaitForFirstConsumer
allowVolumeExpansion: true
{{- if eq $provisioner "ebs.csi.eks.amazonaws.com" }}
allowedTopologies:
  - matchLabelExpressions:
      - key: eks.amazonaws.com/compute-type
        values:
          - auto
{{ end }}
{{ end }}
{{- $eksAlb := dig "ingress" "eksAutoMode" dict $bootstrap -}}
{{- if dig "enabled" false $eksAlb }}
{{- $ingressClassName := required "clusterBootstrap.ingress.eksAutoMode.name is required when enabled" $eksAlb.name -}}
{{- $controller := required "clusterBootstrap.ingress.eksAutoMode.controller is required when enabled" $eksAlb.controller -}}
---
apiVersion: eks.amazonaws.com/v1
kind: IngressClassParams
metadata:
  name: {{ $ingressClassName | quote }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
spec:
  scheme: {{ default "internet-facing" $eksAlb.scheme | quote }}
  {{ with $eksAlb.subnetIds }}
  subnets:
    ids:
      {{ range . }}
      - {{ . | quote }}
      {{ end }}
  {{ end }}
---
apiVersion: networking.k8s.io/v1
kind: IngressClass
metadata:
  name: {{ $ingressClassName | quote }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
spec:
  controller: {{ $controller | quote }}
  parameters:
    apiGroup: eks.amazonaws.com
    kind: IngressClassParams
    name: {{ $ingressClassName | quote }}
{{ end }}
{{- $azureAgc := dig "ingress" "azureApplicationGatewayForContainers" dict $bootstrap -}}
{{- if dig "enabled" false $azureAgc }}
{{- $azureAlb := required "clusterBootstrap.ingress.azureApplicationGatewayForContainers.applicationLoadBalancer is required when enabled" $azureAgc.applicationLoadBalancer -}}
{{- $azureAlbName := required "clusterBootstrap.ingress.azureApplicationGatewayForContainers.applicationLoadBalancer.name is required when enabled" $azureAlb.name -}}
{{- $azureAlbNamespace := required "clusterBootstrap.ingress.azureApplicationGatewayForContainers.applicationLoadBalancer.namespace is required when enabled" $azureAlb.namespace -}}
{{- $azureAssociationSubnetId := required "clusterBootstrap.ingress.azureApplicationGatewayForContainers.applicationLoadBalancer.associationSubnetId is required when enabled" $azureAlb.associationSubnetId -}}
---
apiVersion: alb.networking.azure.io/v1
kind: ApplicationLoadBalancer
metadata:
  name: {{ $azureAlbName | quote }}
  namespace: {{ $azureAlbNamespace | quote }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
spec:
  associations:
    - {{ $azureAssociationSubnetId | quote }}
{{ end }}
{{- $eksArm64NodePool := dig "compute" "eksAutoMode" "arm64NodePool" dict $bootstrap -}}
{{- if dig "enabled" false $eksArm64NodePool }}
{{- $nodePoolName := required "clusterBootstrap.compute.eksAutoMode.arm64NodePool.name is required when enabled" $eksArm64NodePool.name -}}
{{- $nodeClassName := required "clusterBootstrap.compute.eksAutoMode.arm64NodePool.nodeClassName is required when enabled" $eksArm64NodePool.nodeClassName -}}
---
apiVersion: karpenter.sh/v1
kind: NodePool
metadata:
  name: {{ $nodePoolName | quote }}
  labels:
    {{- include "deployment.labels" . | nindent 4 }}
spec:
  template:
    spec:
      nodeClassRef:
        group: eks.amazonaws.com
        kind: NodeClass
        name: {{ $nodeClassName | quote }}
      requirements:
        - key: karpenter.sh/capacity-type
          operator: In
          values:
            - {{ default "on-demand" $eksArm64NodePool.capacityType | quote }}
        - key: kubernetes.io/arch
          operator: In
          values:
            - "arm64"
        - key: eks.amazonaws.com/instance-category
          operator: In
          values:
            {{ range (default (list "c" "m" "r") $eksArm64NodePool.instanceCategories) }}
            - {{ . | quote }}
            {{ end }}
        - key: eks.amazonaws.com/instance-generation
          operator: Gt
          values:
            - {{ default "5" $eksArm64NodePool.minInstanceGeneration | quote }}
  {{ with $eksArm64NodePool.limits }}
  limits:
    {{ with .cpu }}
    cpu: {{ . | quote }}
    {{ end }}
    {{ with .memory }}
    memory: {{ . | quote }}
    {{ end }}
  {{ end }}
{{ end }}
{{- $metrics := dig "metricsServer" dict $bootstrap -}}
{{- if dig "enabled" false $metrics }}
---
apiVersion: v1
kind: ServiceAccount
metadata:
  name: metrics-server
  namespace: kube-system
  labels:
    k8s-app: metrics-server
    {{- include "deployment.labels" . | nindent 4 }}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: system:aggregated-metrics-reader
  labels:
    k8s-app: metrics-server
    rbac.authorization.k8s.io/aggregate-to-admin: "true"
    rbac.authorization.k8s.io/aggregate-to-edit: "true"
    rbac.authorization.k8s.io/aggregate-to-view: "true"
    {{- include "deployment.labels" . | nindent 4 }}
rules:
  - apiGroups: ["metrics.k8s.io"]
    resources: ["pods", "nodes"]
    verbs: ["get", "list", "watch"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: system:metrics-server
  labels:
    k8s-app: metrics-server
    {{- include "deployment.labels" . | nindent 4 }}
rules:
  - apiGroups: [""]
    resources: ["nodes/metrics"]
    verbs: ["get"]
  - apiGroups: [""]
    resources: ["pods", "nodes"]
    verbs: ["get", "list", "watch"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: metrics-server-auth-reader
  namespace: kube-system
  labels:
    k8s-app: metrics-server
    {{- include "deployment.labels" . | nindent 4 }}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: extension-apiserver-authentication-reader
subjects:
  - kind: ServiceAccount
    name: metrics-server
    namespace: kube-system
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: metrics-server:system:auth-delegator
  labels:
    k8s-app: metrics-server
    {{- include "deployment.labels" . | nindent 4 }}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: system:auth-delegator
subjects:
  - kind: ServiceAccount
    name: metrics-server
    namespace: kube-system
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: system:metrics-server
  labels:
    k8s-app: metrics-server
    {{- include "deployment.labels" . | nindent 4 }}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: system:metrics-server
subjects:
  - kind: ServiceAccount
    name: metrics-server
    namespace: kube-system
---
apiVersion: v1
kind: Service
metadata:
  name: metrics-server
  namespace: kube-system
  labels:
    k8s-app: metrics-server
    {{- include "deployment.labels" . | nindent 4 }}
spec:
  selector:
    k8s-app: metrics-server
  ports:
    - name: https
      port: 443
      protocol: TCP
      targetPort: https
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: metrics-server
  namespace: kube-system
  labels:
    k8s-app: metrics-server
    {{- include "deployment.labels" . | nindent 4 }}
spec:
  selector:
    matchLabels:
      k8s-app: metrics-server
  template:
    metadata:
      labels:
        k8s-app: metrics-server
    spec:
      serviceAccountName: metrics-server
      {{- with $.Values.runtime.imagePullSecrets }}
      imagePullSecrets:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      containers:
        - name: metrics-server
          image: {{ include "deployment.mirroredImage" (dict "root" $ "image" (default "registry.k8s.io/metrics-server/metrics-server:v0.8.1" $metrics.image)) | quote }}
          imagePullPolicy: IfNotPresent
          args:
            - --cert-dir=/tmp
            - --secure-port=10250
            - --kubelet-preferred-address-types=InternalIP,ExternalIP,Hostname
            - --kubelet-use-node-status-port
            - --metric-resolution=15s
          ports:
            - name: https
              containerPort: 10250
              protocol: TCP
          livenessProbe:
            httpGet:
              path: /livez
              port: https
              scheme: HTTPS
            initialDelaySeconds: 10
            periodSeconds: 10
          readinessProbe:
            httpGet:
              path: /readyz
              port: https
              scheme: HTTPS
            initialDelaySeconds: 20
            periodSeconds: 10
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            runAsNonRoot: true
            runAsUser: 1000
          volumeMounts:
            - name: tmp
              mountPath: /tmp
      volumes:
        - name: tmp
          emptyDir: {}
---
apiVersion: apiregistration.k8s.io/v1
kind: APIService
metadata:
  name: v1beta1.metrics.k8s.io
  labels:
    k8s-app: metrics-server
    {{- include "deployment.labels" . | nindent 4 }}
spec:
  service:
    name: metrics-server
    namespace: kube-system
  group: metrics.k8s.io
  version: v1beta1
  insecureSkipTLSVerify: true
  groupPriorityMinimum: 100
  versionPriority: 100
{{- end }}
"#
    .to_string()
}

fn eks_values_example(analysis: &ChartAnalysis) -> String {
    cloud_identity_example(
        analysis,
        "eks.amazonaws.com/role-arn",
        "arn:aws:iam::123456789012:role",
    )
}

fn gke_values_example(analysis: &ChartAnalysis) -> String {
    cloud_identity_example(
        analysis,
        "iam.gke.io/gcp-service-account",
        "deployment@project.iam.gserviceaccount.com",
    )
}

fn aks_values_example(analysis: &ChartAnalysis) -> String {
    cloud_identity_example(
        analysis,
        "azure.workload.identity/client-id",
        "00000000-0000-0000-0000-000000000000",
    )
}

/// Values a GitOps install sets, written as the `values` of a Flux
/// HelmRelease or the `valuesObject` of an Argo CD Application. `indent` is
/// the number of spaces the block starts at. The values are the ones the Helm CLI
/// install uses.
fn gitops_values(indent: usize) -> String {
    let block = r#"management:
  url: https://manager.example.com
  # The one-use code, with the deployment ID and audience that come with it. Once the
  # Operator is enrolled it ignores the code, so applying these values again changes
  # nothing. To keep the code out of Git, create a Secret and use
  # `enrollmentCodeSecret: {name: my-enrollment-code, key: enrollment-code}` instead
  # (and set `runtime.imagePullSecrets` for the first image pull).
  enrollmentCode: replace-with-the-enrollment-code
  deploymentId: dep_replace_me
  audience: https://manager.example.com
# The deployment's resource prefix, as the manager reports it. The Operator names the
# service accounts from it; if it differs from this value the deployment stays provisioning.
serviceAccountPrefix: replace-with-the-resource-prefix
# The Terraform module's chart_infrastructure_json output.
infrastructure: {}
"#;
    block
        .lines()
        .map(|line| format!("{}{line}\n", " ".repeat(indent)))
        .collect()
}

/// Flux: an OCIRepository that follows the manager's chart versions, and a
/// HelmRelease that installs them.
fn flux_example(chart_name: &str) -> String {
    format!(
        r#"# Install this chart with Flux. Use one namespace per install.
#
# Create the `deployment-registry` Secret (kubernetes.io/dockerconfigjson) in the
# namespace first: Flux uses it to pull the chart from the manager.
#
# `semver: "1.x"` takes every new chart version. A new Operator image is a new chart
# version, so the Operator upgrades through Flux without a git change. Pin an exact
# version here to hold it. Use `v1` instead of `v1beta2` on Flux 2.6 and newer.
apiVersion: source.toolkit.fluxcd.io/v1beta2
kind: OCIRepository
metadata:
  name: {chart_name}
spec:
  interval: 10m
  url: oci://manager.example.com/charts/{chart_name}
  ref:
    semver: "1.x"
  secretRef:
    name: deployment-registry
---
apiVersion: helm.toolkit.fluxcd.io/v2
kind: HelmRelease
metadata:
  name: {chart_name}
spec:
  interval: 10m
  # The chart's setup check runs as a Helm hook that waits up to 13 minutes; Flux's default
  # Helm timeout is 5 minutes. This applies to install and upgrade.
  timeout: 15m
  # Without retries Flux marks the release Stalled after one failed install or upgrade and
  # stops until someone forces a reconcile.
  install:
    remediation:
      retries: 3
  upgrade:
    remediation:
      retries: 3
  chartRef:
    kind: OCIRepository
    name: {chart_name}
  values:
{values}"#,
        values = gitops_values(4)
    )
}

/// Argo CD: an Application that renders this chart from the manager's registry.
fn argocd_example(chart_name: &str) -> String {
    format!(
        r#"# Install this chart with Argo CD. Use one namespace per install.
#
# Register the manager's registry as an Argo CD OCI repository with the install
# credentials, so Argo CD can pull the chart.
#
# `targetRevision: "1.*"` follows new chart versions, and a new Operator image is a new
# chart version. Recent Argo CD versions resolve ranges for OCI Helm sources; check
# yours. Where it doesn't, pin an exact version and let Renovate or Argo CD Image
# Updater open the bump.
#
# The Remote Operator depends on Helm release history; use Helm or Flux for it.
apiVersion: argoproj.io/v1alpha1
kind: Application
metadata:
  name: {chart_name}
  namespace: argocd
  # Without the first finalizer, deleting the Application leaves the chart's own objects in
  # the namespace. The second makes Argo CD run the chart's PreDelete cleanup on delete; an
  # Application that lists only the first can lose it on a hard refresh or re-apply, and the
  # delete then skips the cleanup.
  finalizers:
    - resources-finalizer.argocd.argoproj.io
    - pre-delete-finalizer.argocd.argoproj.io
spec:
  project: default
  source:
    repoURL: manager.example.com/charts
    chart: {chart_name}
    targetRevision: "1.*"
    helm:
      valuesObject:
{values}  destination:
    server: https://kubernetes.default.svc
    namespace: {chart_name}
  syncPolicy:
    automated:
      prune: true
      selfHeal: true
    syncOptions:
      - CreateNamespace=true
"#,
        values = gitops_values(8)
    )
}

fn onprem_values_example(analysis: &ChartAnalysis) -> String {
    let mut yaml = external_bindings_initialize_example_values();
    append_service_accounts(&mut yaml, analysis);
    yaml.push('\n');
    append_infrastructure(&mut yaml, analysis);
    append_services(&mut yaml, analysis);
    yaml
}

fn cloud_identity_example(
    analysis: &ChartAnalysis,
    annotation: &str,
    identity_prefix: &str,
) -> String {
    let mut yaml = registered_setup_example_values();
    yaml.push_str("serviceAccounts:\n");
    if analysis.service_accounts.is_empty() {
        yaml.push_str("  {}\n");
    } else {
        for name in &analysis.service_accounts {
            let value = if annotation == "eks.amazonaws.com/role-arn" {
                format!("{identity_prefix}/{}-{name}", "deployment")
            } else if annotation == "iam.gke.io/gcp-service-account" {
                identity_prefix.to_string()
            } else {
                identity_prefix.to_string()
            };
            yaml.push_str(&format!(
                "  {}:\n    annotations:\n      {}: {}\n    labels: {{}}\n",
                yaml_key(name),
                yaml_key(annotation),
                yaml_string(&value)
            ));
        }
    }
    append_services(&mut yaml, analysis);
    yaml
}

fn registered_setup_example_values() -> String {
    r#"management:
  token: "dg_replace_me"
  name: "production"
  url: "https://management.example.com"
  deploymentId: "dep_replace_me"
  updates: auto
  telemetry: auto
  healthChecks: "on"

"#
    .to_string()
}

fn external_bindings_initialize_example_values() -> String {
    r#"management:
  token: "dg_replace_me"
  name: "production"
  url: "https://management.example.com"
  deploymentId: null
  updates: auto
  telemetry: auto
  healthChecks: "on"

stackSettings:
  deploymentModel: pull
  network: null
  domains: null
  updates: auto
  telemetry: auto
  heartbeats: "on"

"#
    .to_string()
}

fn bootstrap_values_example() -> String {
    r#"# Keep this file private. Do not commit installation credentials.
management:
  token: "replace-with-bootstrap-token"
  url: "https://management.example.com"

# Identity storage and encryption are configured automatically.
# If your cluster has no suitable default storage class, uncomment:
# runtime:
#   data:
#     persistence:
#       storageClassName: "your-storage-class"

# Add the application inputs required by this chart.
inputValues: {}
"#
    .to_string()
}

fn readme_md(chart_name: &str) -> String {
    let namespace = chart_name.chars().take(63).collect::<String>();
    let namespace = namespace.trim_end_matches('-');
    format!(
        r#"# {chart_name}

## Install

For a managed package, use the installation command supplied by its deployment
page. The chart supplies storage and encryption defaults; a values file is only
needed for additional configuration. To prepare an installation manually, copy
the bootstrap example:

```bash
cp examples/bootstrap.yaml install-values.yaml
```

Edit `install-values.yaml` to set a bootstrap token and any application
`inputValues` required by this chart. Set the management endpoint only when the
installation service supplies an override or the chart has no endpoint default.
The chart generates nothing at render time. The Operator creates its encryption key
in its own Secret on first start. Keep credentials and any values file containing them private.

```bash
helm install {chart_name} . --namespace={namespace} --create-namespace --values install-values.yaml --atomic --wait --timeout 15m
```

The install lists the cluster's StorageClasses to fail early, naming the fix, when the
Operator's identity claim could not bind. An installer limited to the release namespace
cannot list them, and Helm then fails with a forbidden error; add
`--set runtime.data.persistence.storageClassCheck=false` for such an installer.
The check also refuses a cluster with no default StorageClass when the claim is meant to bind
to a pre-provisioned PersistentVolume that has no class; set `storageClassCheck=false` for that too.

Managed packages can supply the project's resolved management endpoint as a
chart default. The installation service supplies an override when the selected
manager or active custom domain differs from that captured default. Existing
runtime installations retain their installed endpoint across chart upgrades unless
`management.url` explicitly supplies a new endpoint. `management.defaultUrl` is
the package default, used only for an installation without an assigned endpoint.
The chart does not assume a hosted endpoint. The setup item defaults to `deployment`; override
`management.setupItem` when your setup link selects another item. Leave
`management.deploymentId` unset for a new installation. Set it only when
connecting an already registered
deployment; see `examples/<target>.yaml` for EKS, GKE, AKS, and on-premises
bindings and service-account identities.

## Credentials and storage

The one-use enrollment code (`management.enrollmentCode`, or `management.enrollmentCodeSecret`
to keep it out of Git) or the bootstrap token is exchanged for a deployment credential
on first connection. After that the Operator ignores the code, so applying the same values
again changes nothing.

The chart renders no random value: two renders with the same values are identical, with or
without cluster access. The Operator creates one Secret, `<release>-operator`, on its first
start, with its encryption key, the log collector token and the in-cluster Postgres
passwords. It creates a value only when it is missing and never replaces one, so restarts
never rotate it. Pods that use it wait until it exists. Keep that Secret: the encryption key
makes the stored state readable, and a missing key must be restored, not regenerated; the
Operator refuses to start on existing state without it. Uninstalling the release leaves the
Secret in place, with the retained runtime volume.

The code or token in the values becomes a bootstrap pull Secret (`<release>-bootstrap-pull`)
for the first image pull. The Operator creates `<release>-registry` and keeps its own,
longer-lived pull credential there; the chart does not render it on a new install, so a tool
that applies the chart again cannot overwrite it. With `enrollmentCodeSecret` the chart cannot
read the code, so set `runtime.imagePullSecrets` for the first image pull.

The Operator image changes with the chart version. `runtime.image.selfUpdate` is off by default.

Runtime persistence is on by default and required for bootstrap installations.
The identity, deployment credential, and log cursor survive Pod replacement.
Keep an existing installation's identity claim unchanged; moving from ephemeral
storage or to another claim requires migrating the state before an upgrade.
The chart uses the cluster's default storage class; set
`runtime.data.persistence.storageClassName` only when needed, or supply
`runtime.data.persistence.existingClaim`. It does not install a storage driver.
A Remote Operator uses its own mandatory identity PVC.

## Auto-updates

`management.updates: auto` follows the release channel selected by the setup
link. Automatic workload updates do not require running Helm again. Helm owns
the Operator installation and its permissions; upgrade the chart to change those.

`inputValues` register the deployment and cannot change through Helm upgrades;
edit them in the deployment dashboard and retain the original Helm values.
Preview upgrades with `helm upgrade --dry-run=server` so the chart can compare
values with the installed Secret. Client-side `helm template --is-upgrade`
cannot do that. Run the upgrade itself with `--atomic --wait --timeout 15m`, the
same as the install: the setup check that runs before it can take several minutes
on nodes that start slowly, and Helm's default timeout is 5 minutes.

## Workload priority

A stack can declare a priority level on a container or daemon: `critical`, `high`,
`normal` or `low`. The levels say which workloads matter more under node pressure;
the cluster administrator decides which Kubernetes PriorityClass each level means.
Map them in the install values:

```yaml
runtime:
  workloadPriority:
    classes:
      critical: platform-critical
      high: platform-high
      normal: ""
      low: platform-batch
```

A workload gets the class mapped to its level. A workload with no declared level, or
a level whose entry is empty, gets no `priorityClassName`, as before. An install
that sets none of these values renders and restarts exactly as it did.

PriorityClasses are cluster-scoped, so the Operator never creates them. Point the
levels at classes your cluster already has, or set
`runtime.workloadPriority.create: true` and Helm creates `<release>-<hash>-critical`,
`-high`, `-normal` and `-low` (the hash keeps same-named releases in different namespaces apart) (values 1000000, 100000, 0 and -100, never the
default class) for any level you did not map yourself. Creating them needs
cluster-scoped rights from whoever runs Helm. Removing the release removes the
classes; running pods keep the priority they were admitted with.

If a mapped class does not exist, Kubernetes rejects the pods and the workload
reports `no PriorityClass with name ...`, followed by the values key to fix.
Changing a mapping restarts only the workloads at that level. Sandboxes do not use
priority levels, and platforms other than Kubernetes ignore the field.

## Logs

Log collection is off by default. Enable it and choose one mode:

```yaml
logCollector:
  enabled: true
  mode: podApi
```

`podApi` reads selected Pod logs through the Operator's namespace-scoped
`pods/log` permission. It adds no collector Pod or node mount. This fits small
deployments and clusters that restrict node access. The Operator supports 32
concurrent streams by default (`logCollector.maxStreams`, up to 256) and a
bounded 64 MiB queue. Kubernetes exposes only retained Pod logs, so rotation
or a prolonged API outage can lose lines. The runtime Operator keeps
its resume cursor on the runtime PVC by default. Explicitly configured ephemeral
runtime storage can replay retained lines after Pod replacement. A Remote
Operator keeps its cursor on its own mandatory identity PVC.

`nodeAgent` runs a Fluent Bit DaemonSet and reads the selected Pod log files on
each node. Choose it for larger workloads in clusters that permit read-only
host log mounts. It uses `logCollector.image` and `logCollector.resources`.
The chart installs only the selected mode. Scope both modes with
`logCollector.scope`; switching modes can replay previously forwarded lines.
If the Remote Operator uses `nodeAgent` and its setup-owned collector token is
rotated, set `remoteOperator.collectorTokenRevision` to the new token's
64-character SHA-256 hex digest during the chart upgrade. This restarts both
the receiver and the DaemonSet with the new credential.

Node collectors use their own `app.kubernetes.io/name` label so
receiver selectors do not match collector Pods. Charts generated before this
label change used the receiver's name label. The collector DaemonSets now have
a `v2` name so `helm upgrade` creates the new DaemonSet and removes the old one
without changing its immutable selector. Collector ConfigMap, ServiceAccount
and RBAC names stay the same. The receiver Deployment keeps its existing
selector and identity. The replacement collector starts with an empty
log buffer and reads the selected log files from the beginning. When switching
from nodeAgent to podApi, the Operator checks both collector names and waits for
their Pods to stop, including when the chart is rendered without cluster access.
Use an Operator image built with this chart version for that transition.

## Flux and Argo CD

Flux and Argo CD install this chart with the values the Helm CLI uses: the manager URL,
the enrollment code (or the Secret that holds it) and, if the stack needs them, its
infrastructure bindings. `examples/gitops/flux.yaml` and `examples/gitops/argocd.yaml` show
the full setup. Use one namespace per install. The chart renders the same manifests with
and without cluster access, so Argo CD can render it offline. Re-applying the same values
after the code is spent changes nothing. The Operator image changes with the chart version.
Deleting an Argo CD Application (3.3 or newer) runs the cleanup Job as a PreDelete hook.

The Remote Operator depends on Helm release history and runs under Helm or Flux only, not
Argo CD.

## Permissions

The Operator runs under one ServiceAccount with a Role in the release
namespace and a ClusterRole for node health. The application's own
ServiceAccounts get only the rules their permission profile needs.

| Resource | Verbs | Why |
| --- | --- | --- |
| `configmaps`, `secrets`, `services`, `pods`, `persistentvolumeclaims` | all | Creates and updates what the application's containers, workers and daemons need |
| `pods/log` | `get` | Reads Pod logs; only with `logCollector.mode: podApi` |
| `serviceaccounts` | `get` | Reads the application ServiceAccounts the chart created |
| `events` | `get`, `list`, `watch` | Reports why a workload can't start |
| `deployments`, `statefulsets`, `daemonsets`, `replicasets` (`apps`) | all | Runs the application's workloads |
| `pods` (`metrics.k8s.io`) | `get`, `list`, `watch` | Resource usage in health reports |
| `jobs` (`batch`) | all | Build and one-off jobs |
| `networkpolicies` | all | A container with network settings gets a NetworkPolicy |
| `ingresses`; `gateways`, `httproutes` (Gateway API) | all | Public endpoints, for the exposure mode in `stackSettings.kubernetes.exposure` |
| `healthcheckpolicies` (`networking.gke.io`, `alb.networking.azure.io`) | all | Load balancer health checks for public routes on GKE and AKS |
| `nodes`; `nodes` (`metrics.k8s.io`) (ClusterRole) | `get`, `list`, `watch` | Node health; turn off with `heartbeat.collection.nodes.enabled: false` |

Set `rbac.routing.enabled: false` to leave the Ingress, Gateway, HTTPRoute and
health check rules out of the Role, for a stack whose
`stackSettings.kubernetes.exposure` is disabled. It is on by default.

## Upgrades and availability

The Operator is one replica and its Deployment uses the `Recreate` strategy:
during a chart upgrade the old Pod stops before the new one starts, so the
Operator is unavailable for the time the new Pod takes to become ready. The
application's own workloads keep running. Releases and health reports resume
when the Operator is back.

An upgrade that changes the Helm history can run a post-upgrade Job
(`runtime-cleanup-history-prune`). It deletes Helm release revisions older
than the first revision that is safe to roll back to, so a rollback can't
restore a release without the runtime cleanup scope. It runs with a read-only
root filesystem and a memory limit, and a failed run stays for a day for
debugging. The pre-delete Job (`cleanup`) removes the Operator's runtime objects
on `helm uninstall`, with the same limits.

## Outbound connections

The Operator connects to:

- the management URL (`management.url`), for sync, deployment credentials and, when enabled, logs, metrics and telemetry;
- the Kubernetes API server of its own cluster;
- the registry of `runtime.image.repository` (the manager's registry when `runtime.image.pullWithManagementToken` is set), to pull the Operator image;
- each service named in `infrastructure` (for example the object store, database or queue), and the cloud APIs the Pod's identity is allowed to call.

The `nodeAgent` log collector reads logs on each node and sends them to the Operator in the cluster.
"#
    )
}

fn sanitize_chart_name(value: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in value.chars() {
        let next = if ch.is_ascii_alphanumeric() {
            last_dash = false;
            ch.to_ascii_lowercase()
        } else if !last_dash {
            last_dash = true;
            '-'
        } else {
            continue;
        };
        out.push(next);
    }
    let out = out.trim_matches('-');
    if out.is_empty() {
        "deployment".to_string()
    } else {
        out.chars()
            .take(63)
            .collect::<String>()
            .trim_matches('-')
            .to_string()
    }
}

fn yaml_key(value: &str) -> String {
    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.')
    {
        value.to_string()
    } else {
        yaml_string(value)
    }
}

fn yaml_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn helm_string(value: &str) -> String {
    serde_json::to_string(value).expect("a string can always be serialized as JSON")
}

fn ensure_trailing_newline(mut value: String) -> String {
    if !value.ends_with('\n') {
        value.push('\n');
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::{
        import::data::AzureApplicationGatewayForContainersBootstrap, KubernetesCluster,
        KubernetesClusterOutputs, KubernetesClusterOwnership, KubernetesClusterProvider,
        PermissionProfile, Queue, RemoteStackManagement, Resource, ResourceLifecycle,
        ResourceOutputs, ResourceStatus, StackResourceState, Storage, WorkerCode,
        WorkerPublicEndpoint, WorkerTrigger,
    };
    use serde::Deserialize;
    use serde_yaml::Value as YamlValue;

    fn operator_test_manifest() -> String {
        generate_operator_manifest(OperatorManifestOptions {
            custom_operation_permissions: &[],
            manager_url: "https://manager.example.com",
            group_token: "ax_dg_test",
            encryption_key: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            image: "registry.example.com/operator:test",
            log_collector: None,
            stack_settings: None,
            project_name: "my-saas",
            environment_name: Some("acme-prod-eu"),
            install_namespace: Some("demo"),
            label_domain: None,
            scope: OperatorScope::Namespace,
            label_selector: None,
            permission: OperatorPermission::Diagnostics,
            format: OperatorOutputFormat::RawManifest,
        })
        .expect("operator manifest should render")
    }

    fn operator_test_manifest_with_log_collector() -> String {
        generate_operator_manifest(OperatorManifestOptions {
            custom_operation_permissions: &[],
            manager_url: "https://manager.example.com",
            group_token: "ax_dg_test",
            encryption_key: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            image: "registry.example.com/operator:test",
            log_collector: Some(OperatorLogCollectorOptions {
                image: "fluent/fluent-bit:3.2",
                token: "collector-secret",
                pod_label_key: None,
                pod_label_value: None,
            }),
            stack_settings: None,
            project_name: "my-saas",
            environment_name: Some("acme-prod-eu"),
            install_namespace: Some("demo"),
            label_domain: None,
            scope: OperatorScope::Namespace,
            label_selector: None,
            permission: OperatorPermission::Diagnostics,
            format: OperatorOutputFormat::RawManifest,
        })
        .expect("operator manifest should render")
    }

    fn operator_test_manifest_with_stack_settings() -> String {
        let stack_settings = StackSettings {
            updates: alien_core::UpdatesMode::ApprovalRequired,
            ..Default::default()
        };
        generate_operator_manifest(OperatorManifestOptions {
            custom_operation_permissions: &[],
            manager_url: "https://manager.example.com",
            group_token: "ax_dg_test",
            encryption_key: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            image: "registry.example.com/operator:test",
            log_collector: None,
            stack_settings: Some(&stack_settings),
            project_name: "my-saas",
            environment_name: Some("acme-prod-eu"),
            install_namespace: Some("demo"),
            label_domain: None,
            scope: OperatorScope::Namespace,
            label_selector: None,
            permission: OperatorPermission::Diagnostics,
            format: OperatorOutputFormat::RawManifest,
        })
        .expect("operator manifest should render")
    }

    fn operator_env_value<'a>(deployment: &'a YamlValue, name: &str) -> Option<&'a str> {
        deployment
            .get("spec")
            .and_then(|spec| spec.get("template"))
            .and_then(|template| template.get("spec"))
            .and_then(|spec| spec.get("containers"))
            .and_then(YamlValue::as_sequence)
            .and_then(|containers| containers.first())
            .and_then(|container| container.get("env"))
            .and_then(YamlValue::as_sequence)?
            .iter()
            .find(|entry| yaml_str(entry, "name") == Some(name))
            .and_then(|entry| yaml_str(entry, "value"))
    }

    fn parse_manifest_docs(manifest: &str) -> Vec<YamlValue> {
        serde_yaml::Deserializer::from_str(manifest)
            .map(|doc| YamlValue::deserialize(doc).expect("manifest doc should parse as YAML"))
            .filter(|doc| !doc.is_null())
            .collect()
    }

    fn yaml_str<'a>(value: &'a YamlValue, key: &str) -> Option<&'a str> {
        value.get(key).and_then(YamlValue::as_str)
    }

    fn yaml_path<'a>(value: &'a YamlValue, path: &[&str]) -> Option<&'a YamlValue> {
        path.iter().try_fold(value, |current, key| current.get(key))
    }

    fn docs_by_kind(docs: &[YamlValue], kind: &str) -> Vec<YamlValue> {
        docs.iter()
            .filter(|doc| yaml_str(doc, "kind") == Some(kind))
            .cloned()
            .collect()
    }

    #[test]
    fn operator_manifest_renders_flat_namespaced_documents() {
        let docs = parse_manifest_docs(&operator_test_manifest());
        let kinds = docs
            .iter()
            .map(|doc| yaml_str(doc, "kind").expect("doc should have kind"))
            .collect::<Vec<_>>();

        assert_eq!(
            kinds,
            vec![
                // The access-request CRD is cluster-scoped and leads the manifest
                // so the kind is registered before any namespaced object.
                "CustomResourceDefinition",
                "ServiceAccount",
                "Role",
                "RoleBinding",
                "Secret",
                "PersistentVolumeClaim",
                "Deployment"
            ]
        );
        assert!(
            docs_by_kind(&docs, "ClusterRole").is_empty(),
            "operator manifest must not grant cluster-scoped RBAC"
        );
        assert!(
            docs_by_kind(&docs, "ClusterRoleBinding").is_empty(),
            "operator manifest must not bind cluster-scoped RBAC"
        );
        for doc in docs {
            // The CRD is a cluster-scoped object; only namespaced docs carry a
            // metadata.namespace.
            if yaml_str(&doc, "kind") == Some("CustomResourceDefinition") {
                assert!(
                    yaml_path(&doc, &["metadata", "namespace"]).is_none(),
                    "the CRD is cluster-scoped and must not be namespaced"
                );
                continue;
            }
            assert_eq!(
                yaml_path(&doc, &["metadata", "namespace"]).and_then(YamlValue::as_str),
                Some("demo"),
                "every namespaced operator document should be namespaced"
            );
        }
    }

    #[test]
    fn operator_manifest_role_is_read_only_and_does_not_read_secrets() {
        let docs = parse_manifest_docs(&operator_test_manifest());
        let role = docs_by_kind(&docs, "Role")
            .into_iter()
            .next()
            .expect("operator manifest should include Role");
        let rules = role
            .get("rules")
            .and_then(YamlValue::as_sequence)
            .expect("Role should include rules");

        for rule in rules {
            let api_groups = rule
                .get("apiGroups")
                .and_then(YamlValue::as_sequence)
                .expect("rule should include apiGroups")
                .iter()
                .map(|g| g.as_str().expect("apiGroup should be string"))
                .collect::<Vec<_>>();
            let verbs = rule
                .get("verbs")
                .and_then(YamlValue::as_sequence)
                .expect("rule should include verbs")
                .iter()
                .map(|verb| verb.as_str().expect("verb should be string"))
                .collect::<Vec<_>>();

            let resources = rule
                .get("resources")
                .and_then(YamlValue::as_sequence)
                .expect("rule should include resources")
                .iter()
                .map(|resource| resource.as_str().expect("resource should be string"))
                .collect::<Vec<_>>();

            // Secrets are never accessible, on any rule.
            assert!(
                !resources.contains(&"secrets"),
                "operator must not access customer Secrets"
            );

            // The access-request CRD is the operator's own control resource: it
            // materializes access requests and records the approval window in
            // status, but never deletes them.
            if api_groups == vec!["accessrequests.alien"] {
                assert!(
                    verbs.iter().all(|v| matches!(
                        *v,
                        "get" | "list" | "watch" | "create" | "update" | "patch"
                    )),
                    "access-request rule verbs must stay within the materialize/status set: {verbs:?}"
                );
                assert!(
                    !verbs.contains(&"delete") && !verbs.contains(&"deletecollection"),
                    "operator must not delete access-request CRs"
                );
                continue;
            }

            let allowed = ["get", "list", "watch"];
            for v in &verbs {
                assert!(
                    allowed.contains(v),
                    "diagnostic RBAC must be read-only; found '{v}' on {resources:?}"
                );
            }
        }
    }

    #[test]
    fn operator_remediation_without_operations_adds_no_workload_writes() {
        let manifest = generate_operator_manifest(OperatorManifestOptions {
            custom_operation_permissions: &[],
            manager_url: "https://manager.example.com",
            group_token: "ax_dg_test",
            encryption_key: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            image: "registry.example.com/operator:test",
            log_collector: None,
            stack_settings: None,
            project_name: "my-saas",
            environment_name: Some("test"),
            install_namespace: Some("demo"),
            label_domain: None,
            scope: OperatorScope::Namespace,
            label_selector: None,
            permission: OperatorPermission::Remediation,
            format: OperatorOutputFormat::RawManifest,
        })
        .expect("remediation manifest should render");
        let docs = parse_manifest_docs(&manifest);
        let role = docs_by_kind(&docs, "Role").remove(0);
        let rules = role["rules"]
            .as_sequence()
            .expect("Role should include rules");

        let mut writes = BTreeSet::new();
        for rule in rules {
            for group in rule["apiGroups"].as_sequence().unwrap() {
                for resource in rule["resources"].as_sequence().unwrap() {
                    for verb in rule["verbs"].as_sequence().unwrap() {
                        let verb = verb.as_str().unwrap();
                        if !matches!(verb, "get" | "list" | "watch") {
                            writes.insert((
                                group.as_str().unwrap(),
                                resource.as_str().unwrap(),
                                verb,
                            ));
                        }
                    }
                }
            }
        }
        assert_eq!(
            writes,
            BTreeSet::from([
                ("accessrequests.alien", "alienaccessrequests", "create"),
                ("accessrequests.alien", "alienaccessrequests", "update"),
                ("accessrequests.alien", "alienaccessrequests", "patch"),
                (
                    "accessrequests.alien",
                    "alienaccessrequests/status",
                    "update"
                ),
                (
                    "accessrequests.alien",
                    "alienaccessrequests/status",
                    "patch"
                ),
            ])
        );
    }

    #[test]
    fn access_request_crd_is_white_labeled_from_the_brand_domain() {
        // A vendor branded acme.dev gets AcmeAccessRequest, not
        // AlienAccessRequest — the CRD, RBAC, and (elsewhere) the operator
        // runtime all derive from the same brand slug. The brand's DNS shape
        // is never required — it's slugified into the CRD group, never
        // resolved.
        let manifest = generate_operator_manifest(OperatorManifestOptions {
            custom_operation_permissions: &[],
            manager_url: "https://manager.example.com",
            group_token: "ax_dg_test",
            encryption_key: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            image: "registry.example.com/operator:test",
            log_collector: None,
            stack_settings: None,
            project_name: "my-saas",
            environment_name: Some("acme-prod"),
            install_namespace: Some("demo"),
            label_domain: Some("acme.dev"),
            scope: OperatorScope::Namespace,
            label_selector: None,
            permission: OperatorPermission::Diagnostics,
            format: OperatorOutputFormat::RawManifest,
        })
        .expect("branded operator manifest should render");
        let docs = parse_manifest_docs(&manifest);

        let crd = docs_by_kind(&docs, "CustomResourceDefinition")
            .into_iter()
            .next()
            .expect("manifest should include the access-request CRD");
        assert_eq!(
            yaml_path(&crd, &["metadata", "name"]).and_then(YamlValue::as_str),
            Some("acmeaccessrequests.accessrequests.acme")
        );
        assert_eq!(
            yaml_path(&crd, &["spec", "group"]).and_then(YamlValue::as_str),
            Some("accessrequests.acme")
        );
        assert_eq!(
            yaml_path(&crd, &["spec", "names", "kind"]).and_then(YamlValue::as_str),
            Some("AcmeAccessRequest")
        );
        assert_eq!(
            yaml_path(&crd, &["spec", "names", "plural"]).and_then(YamlValue::as_str),
            Some("acmeaccessrequests")
        );
        assert_eq!(
            crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
                ["properties"]["commands"]["items"]["properties"]["params"]
                ["x-kubernetes-preserve-unknown-fields"]
                .as_bool(),
            Some(true),
            "the CRD must retain exact operation parameters for customer review"
        );
        // Not the Alien defaults.
        let text = &manifest;
        assert!(
            !text.contains("alienaccessrequests"),
            "no alien-named resource in a branded build"
        );
        assert!(
            !text.contains("accessrequests.alien"),
            "no alien group in a branded build"
        );

        // RBAC targets the branded group/resource.
        let role = docs_by_kind(&docs, "Role").into_iter().next().unwrap();
        let has_branded_rule = role
            .get("rules")
            .and_then(YamlValue::as_sequence)
            .unwrap()
            .iter()
            .any(|r| {
                r.get("apiGroups")
                    .and_then(YamlValue::as_sequence)
                    .map(|g| g.iter().any(|x| x.as_str() == Some("accessrequests.acme")))
                    .unwrap_or(false)
            });
        assert!(
            has_branded_rule,
            "RBAC must grant the branded access-request group"
        );
    }

    #[test]
    fn operator_manifest_deployment_uses_group_token_and_persistent_identity() {
        let docs = parse_manifest_docs(&operator_test_manifest());
        let deployment = docs_by_kind(&docs, "Deployment")
            .into_iter()
            .next()
            .expect("operator manifest should include Deployment");
        assert_eq!(
            deployment["spec"]["strategy"]["type"].as_str(),
            Some("Recreate"),
            "the replacement must wait for the persisted identity lock owner to stop"
        );
        let env = deployment
            .get("spec")
            .and_then(|spec| spec.get("template"))
            .and_then(|template| template.get("spec"))
            .and_then(|spec| spec.get("containers"))
            .and_then(YamlValue::as_sequence)
            .and_then(|containers| containers.first())
            .and_then(|container| container.get("env"))
            .and_then(YamlValue::as_sequence)
            .expect("operator container should include env");
        let env_names = env
            .iter()
            .filter_map(|entry| entry.get("name").and_then(YamlValue::as_str))
            .collect::<Vec<_>>();

        assert!(env_names.contains(&"OPERATOR_SCOPE"));
        assert!(env_names.contains(&"OPERATOR_PERMISSION"));
        assert!(env_names.contains(&"OPERATOR_INITIAL_DESIRED_RELEASE"));
        assert!(env_names.contains(&"SYNC_TOKEN_FILE"));
        assert!(!env_names.contains(&"OPERATOR_READINESS_PORT"));
        assert!(
            !env_names.contains(&"DEPLOYMENT_ID"),
            "first boot must self-register and then persist deployment identity"
        );
        let container = &deployment["spec"]["template"]["spec"]["containers"][0];
        assert!(
            container.get("readinessProbe").is_none(),
            "standalone manifests accept older pinned Operator images without /ready"
        );
        assert!(
            container.get("ports").is_none(),
            "standalone manifests without a collector expose no container ports"
        );

        // Object names derive from the project (stable per app); the per-environment
        // identity is carried only by OPERATOR_NAME so one project can host many envs.
        assert_eq!(
            operator_env_value(&deployment, "OPERATOR_NAME"),
            Some("acme-prod-eu"),
            "OPERATOR_NAME is the per-environment identity"
        );
        assert_eq!(
            operator_env_value(&deployment, "OPERATOR_INITIAL_DESIRED_RELEASE"),
            Some("none"),
            "a connection manifest must register without requesting a release"
        );
        assert_eq!(
            operator_env_value(&deployment, "KUBERNETES_NAMESPACE"),
            Some("demo")
        );
        assert_eq!(
            deployment
                .get("spec")
                .and_then(|spec| spec.get("template"))
                .and_then(|template| template.get("spec"))
                .and_then(|spec| spec.get("volumes"))
                .and_then(YamlValue::as_sequence)
                .and_then(|volumes| volumes.get(1))
                .and_then(|volume| volume.get("persistentVolumeClaim"))
                .and_then(|claim| claim.get("claimName"))
                .and_then(YamlValue::as_str),
            Some("my-saas-operator-identity")
        );

        let secret = docs_by_kind(&docs, "Secret")
            .into_iter()
            .next()
            .expect("operator manifest should include Secret");
        assert_eq!(
            secret
                .get("stringData")
                .and_then(|data| data.get("sync-token"))
                .and_then(YamlValue::as_str),
            Some("ax_dg_test")
        );
    }

    #[test]
    fn operator_manifest_collects_selected_pod_logs_with_namespaced_read_access() {
        let manifest = operator_test_manifest_with_log_collector();
        let docs = parse_manifest_docs(&manifest);
        let deployment = docs_by_kind(&docs, "Deployment")
            .into_iter()
            .next()
            .expect("Operator Deployment");
        assert_eq!(
            operator_env_value(&deployment, "OPERATOR_POD_LOG_LABEL_KEY"),
            Some("alien.dev/deployment")
        );
        assert_eq!(
            operator_env_value(&deployment, "OPERATOR_POD_LOG_LABEL_VALUE"),
            Some("my-saas-operator")
        );
        assert_eq!(
            operator_env_value(&deployment, "OPERATOR_POD_LOG_LEGACY_DAEMONSET"),
            Some("my-saas-operator-whitelabeled-log-collector")
        );
        assert_eq!(
            operator_env_value(&deployment, "COLLECTOR_TOKEN_FILE"),
            None
        );
        assert!(docs_by_kind(&docs, "DaemonSet").is_empty());
        assert!(docs_by_kind(&docs, "Service").is_empty());
        let log_role = docs_by_kind(&docs, "Role")
            .into_iter()
            .find(|role| {
                role["metadata"]["name"]
                    .as_str()
                    .is_some_and(|name| name.ends_with("-pod-logs"))
            })
            .expect("namespaced Pod log Role");
        assert_eq!(log_role["rules"][0]["resources"][0], "pods/log");
        assert_eq!(log_role["rules"][0]["verbs"][0], "get");
        let binding = docs_by_kind(&docs, "RoleBinding")
            .into_iter()
            .find(|binding| binding["metadata"]["name"] == log_role["metadata"]["name"])
            .expect("Pod log RoleBinding");
        assert_eq!(binding["subjects"][0]["name"], "my-saas-operator");
        assert_eq!(binding["subjects"][0]["namespace"], "demo");
    }

    #[test]
    fn operator_manifest_serializes_stack_settings_without_log_collector() {
        let manifest = operator_test_manifest_with_stack_settings();
        let docs = parse_manifest_docs(&manifest);
        let deployment = docs_by_kind(&docs, "Deployment")
            .into_iter()
            .next()
            .expect("operator manifest should include Deployment");

        assert_eq!(
            operator_env_value(&deployment, "STACK_SETTINGS"),
            Some(r#"{"endpointAccess":"internet","updates":"approval-required"}"#)
        );
        assert!(docs_by_kind(&docs, "DaemonSet").is_empty());
    }

    #[test]
    fn operator_manifest_emits_label_selector_only_when_scoped() {
        // Default test scope has no label selector.
        let docs = parse_manifest_docs(&operator_test_manifest());
        let deployment = docs_by_kind(&docs, "Deployment")
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(
            operator_env_value(&deployment, "OPERATOR_LABEL_SELECTOR"),
            None
        );

        // Namespace scope grants one inventory Role.
        assert_eq!(docs_by_kind(&docs, "Role").len(), 1);
        assert!(docs_by_kind(&docs, "ClusterRole").is_empty());

        // Label scope is cluster-wide: emits the selector env and ClusterRole/
        // ClusterRoleBinding.
        let manifest = generate_operator_manifest(OperatorManifestOptions {
            custom_operation_permissions: &[],
            manager_url: "https://manager.example.com",
            group_token: "ax_dg_test",
            encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            image: "registry.example.com/operator:test",
            log_collector: None,
            stack_settings: None,
            project_name: "my-saas",
            environment_name: Some("acme-prod-eu"),
            install_namespace: Some("demo"),
            label_domain: None,
            scope: OperatorScope::Cluster,
            label_selector: Some("app.kubernetes.io/part-of=my-saas"),
            permission: OperatorPermission::Diagnostics,
            format: OperatorOutputFormat::RawManifest,
        })
        .expect("operator manifest should render");
        let docs = parse_manifest_docs(&manifest);
        let deployment = docs_by_kind(&docs, "Deployment")
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(
            operator_env_value(&deployment, "OPERATOR_LABEL_SELECTOR"),
            Some("app.kubernetes.io/part-of=my-saas")
        );

        assert!(
            docs_by_kind(&docs, "Role").is_empty(),
            "a standalone cluster-scoped Operator binds no namespaced Role"
        );
        let cluster_role = docs_by_kind(&docs, "ClusterRole")
            .into_iter()
            .next()
            .expect("label scope should emit a ClusterRole");
        assert!(
            yaml_path(&cluster_role, &["metadata", "namespace"]).is_none(),
            "ClusterRole must not be namespaced"
        );
        let crb = docs_by_kind(&docs, "ClusterRoleBinding")
            .into_iter()
            .next()
            .expect("label scope should emit a ClusterRoleBinding");
        let subject = crb
            .get("subjects")
            .and_then(YamlValue::as_sequence)
            .and_then(|s| s.first())
            .expect("ClusterRoleBinding should have a subject");
        assert_eq!(
            subject.get("namespace").and_then(YamlValue::as_str),
            Some("demo"),
            "ClusterRoleBinding subject must reference the install namespace"
        );
    }

    #[test]
    fn operator_helm_template_sources_namespace_and_identity_from_helm() {
        let manifest = generate_operator_manifest(OperatorManifestOptions {
            custom_operation_permissions: &[],
            manager_url: "https://manager.example.com",
            group_token: "ax_dg_test",
            encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            image: "registry.example.com/operator:test",
            log_collector: None,
            stack_settings: None,
            project_name: "my-saas",
            // Ignored for Helm output — the value comes from .Values / .Release per install.
            environment_name: None,
            install_namespace: None,
            label_domain: None,
            scope: OperatorScope::Namespace,
            label_selector: None,
            permission: OperatorPermission::Diagnostics,
            format: OperatorOutputFormat::HelmTemplate,
        })
        .expect("helm template should render");

        assert!(manifest.contains("namespace: '{{ .Release.Namespace }}'"));
        assert!(manifest.contains("value: '{{ .Release.Name }}'"));
        assert!(manifest.contains("name: 'my-saas-operator'"));
        assert!(
            manifest.contains("{{- with .Values.remoteOperator.serviceAccountAnnotations }}"),
            "Helm installs must be able to attach AWS, GCP, or Azure workload identity"
        );
        assert!(
            manifest.contains("{{- with .Values.remoteOperator.podLabels }}"),
            "AKS workload identity requires a pod label in addition to the ServiceAccount"
        );
        let files = indexmap::IndexMap::from([
            (
                "Chart.yaml".to_string(),
                "apiVersion: v2\nname: operator-test\nversion: 0.1.0\n".to_string(),
            ),
            (
                "values.yaml".to_string(),
                "remoteOperator: {}\n".to_string(),
            ),
            ("templates/operator.yaml".to_string(), manifest),
        ]);
        for (values, revision) in [
            (None, "0"),
            (Some("remoteOperator:\n  syncTokenRevision: 7\n"), "7"),
        ] {
            let rendered = crate::test_utils::helm_template(&files, values);
            rendered.assert_ok("credential revision and single identity owner");
            let docs = parse_manifest_docs(&rendered.stdout);
            let deployment = docs_by_kind(&docs, "Deployment")
                .into_iter()
                .next()
                .expect("rendered Deployment");
            assert_eq!(
                operator_env_value(&deployment, "SYNC_TOKEN_REVISION"),
                Some(revision)
            );
            assert_eq!(
                deployment["spec"]["strategy"]["type"].as_str(),
                Some("Recreate")
            );
            assert_eq!(
                deployment["spec"]["strategy"].get("rollingUpdate"),
                Some(&YamlValue::Null),
                "clear the previous strategy when upgrading an existing Deployment"
            );
        }
    }

    #[test]
    fn operator_helm_template_passes_operations_and_their_secret_env() {
        let manifest = generate_operator_manifest(OperatorManifestOptions {
            custom_operation_permissions: &[],
            manager_url: "https://manager.example.com",
            group_token: "ax_dg_test",
            encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            image: "registry.example.com/operator:test",
            log_collector: None,
            stack_settings: None,
            project_name: "my-saas",
            environment_name: None,
            install_namespace: None,
            label_domain: None,
            scope: OperatorScope::Namespace,
            label_selector: None,
            permission: OperatorPermission::Diagnostics,
            format: OperatorOutputFormat::HelmTemplate,
        })
        .expect("helm template should render");
        let files = indexmap::IndexMap::from([
            (
                "Chart.yaml".to_string(),
                "apiVersion: v2\nname: operator-test\nversion: 0.1.0\n".to_string(),
            ),
            (
                "values.yaml".to_string(),
                "remoteOperator: {}\n".to_string(),
            ),
            ("templates/operator.yaml".to_string(), manifest),
        ]);
        let env_of = |values: Option<&str>| {
            let rendered = crate::test_utils::helm_template(&files, values);
            rendered.assert_ok("operations values");
            let docs = parse_manifest_docs(&rendered.stdout);
            let deployment = docs_by_kind(&docs, "Deployment")
                .into_iter()
                .next()
                .expect("rendered Deployment");
            deployment["spec"]["template"]["spec"]["containers"][0]["env"]
                .as_sequence()
                .expect("operator env")
                .clone()
        };

        let without = env_of(None);
        assert!(
            without
                .iter()
                .all(|entry| yaml_str(entry, "name") != Some("OPERATOR_OPERATIONS")),
            "no operations are declared unless the values set them"
        );

        let with = env_of(Some(
            r#"remoteOperator:
  operations:
    plugins:
      clickhouse:
        settings:
          url: https://clickhouse:8443
          password: { env: CLICKHOUSE_PASSWORD }
        approval: { "*": auto }
  operationsEnv:
    - name: CLICKHOUSE_PASSWORD
      valueFrom:
        secretKeyRef: { name: clickhouse, key: password }
"#,
        ));
        let operations = with
            .iter()
            .find(|entry| yaml_str(entry, "name") == Some("OPERATOR_OPERATIONS"))
            .and_then(|entry| yaml_str(entry, "value"))
            .expect("OPERATOR_OPERATIONS is set");
        let parsed: alien_core::OperationsConfig =
            serde_json::from_str(operations).expect("the value is the operations JSON");
        let clickhouse = &parsed.plugins["clickhouse"];
        assert_eq!(
            clickhouse.settings["password"],
            alien_core::OperationSettingValue::Env {
                env: "CLICKHOUSE_PASSWORD".to_string()
            }
        );
        assert_eq!(
            clickhouse.approval["*"].decision(),
            alien_core::OperationApprovalDecision::Auto
        );
        let secret = with
            .iter()
            .find(|entry| yaml_str(entry, "name") == Some("CLICKHOUSE_PASSWORD"))
            .expect("operationsEnv entries are added to the Operator");
        assert_eq!(
            secret["valueFrom"]["secretKeyRef"]["name"].as_str(),
            Some("clickhouse")
        );
    }

    #[test]
    fn raw_manifest_requires_install_namespace_and_environment_name() {
        let missing_namespace = generate_operator_manifest(OperatorManifestOptions {
            custom_operation_permissions: &[],
            manager_url: "https://manager.example.com",
            group_token: "ax_dg_test",
            encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            image: "registry.example.com/operator:test",
            log_collector: None,
            stack_settings: None,
            project_name: "my-saas",
            environment_name: Some("acme"),
            install_namespace: None,
            label_domain: None,
            scope: OperatorScope::Namespace,
            label_selector: None,
            permission: OperatorPermission::Diagnostics,
            format: OperatorOutputFormat::RawManifest,
        });
        assert!(
            missing_namespace.is_err(),
            "raw output needs an install namespace"
        );

        let missing_env = generate_operator_manifest(OperatorManifestOptions {
            custom_operation_permissions: &[],
            manager_url: "https://manager.example.com",
            group_token: "ax_dg_test",
            encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            image: "registry.example.com/operator:test",
            log_collector: None,
            stack_settings: None,
            project_name: "my-saas",
            environment_name: None,
            install_namespace: Some("demo"),
            label_domain: None,
            scope: OperatorScope::Namespace,
            label_selector: None,
            permission: OperatorPermission::Diagnostics,
            format: OperatorOutputFormat::RawManifest,
        });
        assert!(missing_env.is_err(), "raw output needs an environment name");

        // Label scope must carry a non-empty selector.
        let empty_label = generate_operator_manifest(OperatorManifestOptions {
            custom_operation_permissions: &[],
            manager_url: "https://manager.example.com",
            group_token: "ax_dg_test",
            encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            image: "registry.example.com/operator:test",
            log_collector: None,
            stack_settings: None,
            project_name: "my-saas",
            environment_name: Some("acme"),
            install_namespace: Some("demo"),
            label_domain: None,
            scope: OperatorScope::Cluster,
            label_selector: Some("   "),
            permission: OperatorPermission::Diagnostics,
            format: OperatorOutputFormat::RawManifest,
        });
        assert!(
            empty_label.is_err(),
            "label scope needs a non-empty selector"
        );
    }

    const TEST_RUNTIME_ENCRYPTION_KEY: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn sample_stack() -> Stack {
        let storage = Storage::new("assets".to_string()).versioning(true).build();
        let queue = Queue::new("jobs".to_string()).build();
        let function = Worker::new("api".to_string())
            .code(WorkerCode::Image {
                image: "example.com/api:1".to_string(),
            })
            .permissions("runtime".to_string())
            .public_endpoint(WorkerPublicEndpoint {
                name: "api".to_string(),
                host_label: None,
                wildcard_subdomains: false,
            })
            .link(&storage)
            .trigger(WorkerTrigger::queue(&queue))
            .build();

        Stack::new("sample-stack".to_string())
            .permission(
                "runtime",
                PermissionProfile::new().global(["storage/data-read"]),
            )
            .add(storage, ResourceLifecycle::Frozen)
            .add(queue, ResourceLifecycle::Frozen)
            .add(function, ResourceLifecycle::Live)
            .build()
    }

    fn sample_product_chart() -> HelmChart {
        sample_product_chart_with_collector(false)
    }

    fn sample_product_chart_with_collector(include_collector: bool) -> HelmChart {
        sample_product_chart_with_collector_and_label_domain(include_collector, None)
    }

    fn sample_product_chart_with_collector_and_label_domain(
        include_collector: bool,
        label_domain: Option<&str>,
    ) -> HelmChart {
        product_chart_for_stack(&sample_stack(), include_collector, label_domain)
    }

    /// `sample_stack` plus an approved dynamic container repository, which is
    /// what lets the API schedule containers on the installed release.
    fn dynamic_container_stack() -> Stack {
        let mut stack = sample_stack();
        stack.dynamic_container_repositories = vec!["registry.example.com/dynamic".to_string()];
        stack
    }

    fn product_chart_for_stack(
        stack: &Stack,
        include_collector: bool,
        label_domain: Option<&str>,
    ) -> HelmChart {
        product_chart_with_operations(stack, include_collector, label_domain, &[])
    }

    fn product_chart_with_operations(
        stack: &Stack,
        include_collector: bool,
        label_domain: Option<&str>,
        operations: &[KubernetesOperationPermissions],
    ) -> HelmChart {
        let registry = HelmRegistry::built_in();
        generate_product_helm_chart(
            stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "sample-stack".to_string(),
            },
            ProductOperatorManifestOptions {
                manifest: OperatorManifestOptions {
                    manager_url: r#"{{ include "deployment.managementUrl" . }}"#,
                    group_token: "",
                    encryption_key: "",
                    image: "registry.example.com/operator@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    log_collector: include_collector.then_some(OperatorLogCollectorOptions {
                        image: "{{ printf \"%s:%s\" .Values.logCollector.image.repository .Values.logCollector.image.tag }}",
                        token: "",
                        pod_label_key: None,
                        pod_label_value: None,
                    }),
                    stack_settings: None,
                    project_name: "remote-sample-stack",
                    environment_name: None,
                    install_namespace: None,
                    label_domain,
                    scope: OperatorScope::Namespace,
                    label_selector: None,
                    custom_operation_permissions: operations,
                    permission: OperatorPermission::Remediation,
                    format: OperatorOutputFormat::HelmTemplate,
                },
                credentials_secret_name: "{{ .Values.remoteOperator.existingSecret.name }}",
                credentials_encryption_key_sha256:
                    "{{ .Values.remoteOperator.existingSecret.encryptionKeySha256 }}",
                resource_name: Some(
                    "{{ printf \"%s-remote-operator\" (include \"deployment.fullname\" .) | trunc 63 | trimSuffix \"-\" }}",
                ),
            },
        )
        .expect("product chart should render")
    }

    /// Exercises Helm lookup against retained objects in a disposable cluster.
    #[test]
    #[ignore = "requires ALIEN_HELM_TEST_CONTEXT and a disposable Kubernetes cluster"]
    fn postgres_reinstall_keeps_the_retained_volume_image() {
        let context = std::env::var("ALIEN_HELM_TEST_CONTEXT").expect("explicit test context");
        let namespace = format!("postgres-reinstall-{}", std::process::id());
        let stack = Stack::new("database-stack".into())
            .add(
                alien_core::Postgres::new("database".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "database-stack".into(),
            },
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        for (name, content) in chart.files {
            let path = directory.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let created = std::process::Command::new("kubectl")
            .args(["--context", &context, "create", "namespace", &namespace])
            .output()
            .unwrap();
        assert!(created.status.success());
        struct TestNamespace<'a> {
            context: &'a str,
            name: &'a str,
        }
        impl Drop for TestNamespace<'_> {
            fn drop(&mut self) {
                let result = std::process::Command::new("kubectl")
                    .args([
                        "--context",
                        self.context,
                        "delete",
                        "namespace",
                        self.name,
                        "--ignore-not-found",
                        "--wait=false",
                    ])
                    .output();
                if !result.as_ref().is_ok_and(|output| output.status.success()) {
                    eprintln!(
                        "Could not clean up test namespace {}: {result:?}",
                        self.name
                    );
                }
            }
        }
        let _namespace = TestNamespace {
            context: &context,
            name: &namespace,
        };
        let helm = |args: &[&str]| {
            std::process::Command::new("helm")
                .args(["--kube-context", &context, "--namespace", &namespace])
                .args(args)
                .args(if args.first() == Some(&"upgrade") {
                    vec!["--set", "postgres.database.enabled=true"]
                } else {
                    Vec::new()
                })
                .output()
                .unwrap()
        };
        let chart_path = directory.path().to_str().unwrap();
        assert!(helm(&["upgrade", "--install", "database", chart_path])
            .status
            .success());
        assert!(helm(&["uninstall", "database"]).status.success());
        let digest_refresh = helm(&[
            "upgrade",
            "--install",
            "database",
            chart_path,
            "--dry-run=server",
            "--set",
            "postgres.database.image.tag=pg17-bookworm@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        ]);
        let same = helm(&[
            "upgrade",
            "--install",
            "database",
            chart_path,
            "--dry-run=server",
        ]);
        let changed = helm(&[
            "upgrade",
            "--install",
            "database",
            chart_path,
            "--dry-run=server",
            "--set",
            "postgres.database.image.tag=pg99-bookworm",
        ]);
        let deleted = std::process::Command::new("kubectl")
            .args([
                "--context",
                &context,
                "delete",
                "namespace",
                &namespace,
                "--wait=true",
            ])
            .output()
            .unwrap();
        assert!(deleted.status.success());
        assert!(same.status.success(), "same image must reuse retained data");
        assert!(
            digest_refresh.status.success(),
            "same tag with a new digest must reuse retained data: {}",
            String::from_utf8_lossy(&digest_refresh.stderr)
        );
        assert!(
            !changed.status.success(),
            "different image must not mount retained data"
        );
        assert!(String::from_utf8_lossy(&changed.stderr).contains("image changes require"));
    }

    #[test]
    fn postgres_sizes_keep_their_meaning_in_kubernetes() {
        for (memory, storage, memory_bytes, storage_bytes) in [
            ("8", "20GiB", 8_589_934_592_u64, 21_474_836_480_u64),
            ("8GiB", "20GB", 8_589_934_592, 20_000_000_000),
            ("512Mi", "20Gi", 536_870_912, 21_474_836_480),
            ("1.5", "500M", 1_610_612_736, 500_000_000),
        ] {
            let stack = Stack::new("database-stack".into())
                .add(
                    alien_core::Postgres::new("database".into())
                        .memory(memory.to_string())
                        .storage(storage.to_string())
                        .build(),
                    ResourceLifecycle::Frozen,
                )
                .build();
            let registry = HelmRegistry::built_in();
            let chart = generate_helm_chart(
                &stack,
                HelmOptions {
                    registry: &registry,
                    stack_settings: StackSettings::default(),
                    chart_name: "database-stack".into(),
                },
            )
            .unwrap();
            let rendered = crate::test_utils::helm_template(
                &chart.files,
                Some("postgres:\n  database:\n    enabled: true\n    existingPasswordSecret: existing-credentials\n    recordedImage: pgvector/pgvector:pg17-bookworm\n"),
            );
            rendered.assert_ok("database quantities");
            let docs = parse_manifest_docs(&rendered.stdout);
            let database = &docs_by_kind(&docs, "StatefulSet")[0];
            let pvc = docs_by_kind(&docs, "PersistentVolumeClaim")
                .into_iter()
                .find(|pvc| pvc["metadata"]["name"].as_str().unwrap().contains("-pg-"))
                .unwrap();
            for (quantity, expected) in [
                (
                    &database["spec"]["template"]["spec"]["containers"][0]["resources"]["requests"]
                        ["memory"],
                    memory_bytes,
                ),
                (
                    &pvc["spec"]["resources"]["requests"]["storage"],
                    storage_bytes,
                ),
            ] {
                let quantity = quantity.as_str().unwrap();
                assert_eq!(
                    alien_core::instance_catalog::parse_memory_bytes(quantity).unwrap(),
                    expected,
                    "{memory} memory and {storage} storage must retain their byte counts"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires ALIEN_HELM_TEST_CONTEXT and a disposable Kubernetes cluster"]
    fn postgres_install_and_upgrade_with_namespace_permissions() {
        let context = std::env::var("ALIEN_HELM_TEST_CONTEXT").expect("explicit test context");
        let namespace = format!("postgres-scoped-{}", std::process::id());
        let user = format!("system:serviceaccount:{namespace}:installer");
        let stack = Stack::new("database-stack".into())
            .add(
                alien_core::Postgres::new("database".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "database-stack".into(),
            },
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        for (name, content) in chart.files {
            let path = directory.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let kubectl = |args: &[&str]| {
            std::process::Command::new("kubectl")
                .args(["--context", &context, "-n", &namespace])
                .args(args)
                .output()
                .unwrap()
        };
        assert!(kubectl(&["create", "namespace", &namespace])
            .status
            .success());
        let result = std::panic::catch_unwind(|| {
            assert!(kubectl(&["create", "serviceaccount", "installer"])
                .status
                .success());
            assert!(kubectl(&[
                "create",
                "role",
                "installer",
                "--verb=*",
                "--resource=secrets,persistentvolumeclaims,services,configmaps,serviceaccounts,pods,pods/log,events,deployments.apps,statefulsets.apps,replicasets.apps,jobs.batch,roles.rbac.authorization.k8s.io,rolebindings.rbac.authorization.k8s.io"
            ])
            .status
            .success());
            assert!(kubectl(&[
                "create",
                "rolebinding",
                "installer",
                "--role=installer",
                &format!("--serviceaccount={namespace}:installer")
            ])
            .status
            .success());
            assert!(!kubectl(&["--as", &user, "get", "namespace", &namespace])
                .status
                .success());
            assert!(kubectl(&[
                "create",
                "secret",
                "generic",
                "database-credentials",
                "--from-literal=password=fixture"
            ])
            .status
            .success());
            let chart_path = directory.path().to_str().unwrap();
            for credentials in ["database-credentials", ""] {
                let release = if credentials.is_empty() {
                    "generated"
                } else {
                    "supplied"
                };
                let values = directory.path().join("test-values.json");
                std::fs::write(
                    &values,
                    serde_json::json!({
                        "heartbeat":{"collection":{"nodes":{"enabled":false}}},
                        "runtime":{"encryption":{"key":"a".repeat(64)}},
                        "postgres":{"database":{
                        "enabled":true, "existingPasswordSecret":credentials,
                        "recordedImage":"pgvector/pgvector:pg17-bookworm"
                    }}})
                    .to_string(),
                )
                .unwrap();
                if !credentials.is_empty() {
                    for action in ["lint", "template"] {
                        let output = std::process::Command::new("helm")
                            .args([
                                "--kube-context",
                                &context,
                                "-n",
                                &namespace,
                                action,
                                chart_path,
                                "-f",
                            ])
                            .arg(&values)
                            .output()
                            .unwrap();
                        assert!(
                            output.status.success(),
                            "{action}: {}",
                            String::from_utf8_lossy(&output.stderr)
                        );
                    }
                }
                for action in ["install", "upgrade"] {
                    eprintln!("namespace-only Role: helm {action} {release}, context={context}, namespace={namespace}, user={user}");
                    let output = std::process::Command::new("helm")
                        .args([
                            "--kube-context",
                            &context,
                            "--kube-as-user",
                            &user,
                            "-n",
                            &namespace,
                            action,
                            release,
                            chart_path,
                            "-f",
                        ])
                        .arg(&values)
                        .output()
                        .unwrap();
                    assert!(
                        output.status.success(),
                        "{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                // The live PVC annotation remains authoritative even with a supplied pin.
                let changed = std::process::Command::new("helm")
                    .args([
                        "--kube-context",
                        &context,
                        "--kube-as-user",
                        &user,
                        "-n",
                        &namespace,
                        "upgrade",
                        release,
                        chart_path,
                        "-f",
                    ])
                    .arg(&values)
                    .args(["--set", "postgres.database.image.tag=pg18-bookworm"])
                    .output()
                    .unwrap();
                assert!(!changed.status.success());
                assert!(
                    String::from_utf8_lossy(&changed.stderr).contains("explicit database upgrade")
                );
            }
        });
        assert!(
            kubectl(&["delete", "namespace", &namespace, "--wait=false"])
                .status
                .success()
        );
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    }

    #[test]
    fn postgres_offline_render_keeps_the_recorded_image() {
        let stack = Stack::new("database-stack".into())
            .add(
                alien_core::Postgres::new("database".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "database-stack".into(),
            },
        )
        .unwrap();
        let mut values = serde_json::json!({"postgres":{"database":{
            "enabled":true,"existingPasswordSecret":"database-credentials",
            "recordedImage":"pgvector/pgvector:pg17-bookworm",
            "image":{"tag":"pg18-bookworm"}
        }}});
        let changed = crate::test_utils::helm_template_for_release(
            &chart.files,
            Some(&values.to_string()),
            "app",
        );
        assert!(
            !changed.is_ok(),
            "offline render must not change the recorded database image"
        );
        assert!(changed.stderr.contains("recordedImage"));
        values["postgres"]["database"]["image"]["tag"] = "pg17-bookworm".into();
        crate::test_utils::helm_template_for_release(
            &chart.files,
            Some(&values.to_string()),
            "app",
        )
        .assert_ok("offline rendering with the installed image pin");
        values["postgres"]["database"]["image"]["tag"] =
            format!("pg17-bookworm@sha256:{}", "b".repeat(64)).into();
        crate::test_utils::helm_template_for_release(
            &chart.files,
            Some(&values.to_string()),
            "app",
        )
        .assert_ok("same image tag with a refreshed digest");
        // No recordedImage: offline rendering pins the shipped image and needs no value.
        values["postgres"]["database"]
            .as_object_mut()
            .unwrap()
            .remove("recordedImage");
        values["postgres"]["database"]["image"]["tag"] = "pg17-bookworm".into();
        crate::test_utils::helm_template_for_release(
            &chart.files,
            Some(&values.to_string()),
            "app",
        )
        .assert_ok("offline render of the shipped image without recordedImage");
        // Changing the image without recordedImage is still refused.
        values["postgres"]["database"]["image"]["tag"] = "pg18-bookworm".into();
        let moved = crate::test_utils::helm_template_for_release(
            &chart.files,
            Some(&values.to_string()),
            "app",
        );
        assert!(!moved.is_ok(), "an image change offline must be refused");
        assert!(moved.stderr.contains("recordedImage"));
    }

    #[test]
    fn postgres_offline_render_generates_no_password() {
        let stack = Stack::new("database-stack".into())
            .add(
                alien_core::Postgres::new("database".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "database-stack".into(),
            },
        )
        .unwrap();
        // The password lives in the Secret the Operator creates, so an offline render needs
        // nothing and is the same every time.
        let owned_values = "postgres:\n  database:\n    enabled: true\n    recordedImage: pgvector/pgvector:pg17-bookworm\n";
        let owned =
            crate::test_utils::helm_template_for_release(&chart.files, Some(owned_values), "app");
        owned.assert_ok("operator-owned database password");
        let again =
            crate::test_utils::helm_template_for_release(&chart.files, Some(owned_values), "app");
        assert_eq!(owned.stdout, again.stdout);
        let owned_docs = parse_manifest_docs(&owned.stdout);
        assert!(docs_by_kind(&owned_docs, "Secret")
            .iter()
            .all(|secret| secret["data"]["password"].is_null()));
        let reference = &docs_by_kind(&owned_docs, "StatefulSet")[0]["spec"]["template"]["spec"]
            ["containers"][0]["env"][2]["valueFrom"]["secretKeyRef"];
        assert_eq!(reference["name"], "app-operator");
        assert_eq!(reference["key"], "postgres-database-password");
        let values = "postgres:\n  database:\n    enabled: true\n    existingPasswordSecret: database-credentials\n    recordedImage: pgvector/pgvector:pg17-bookworm\n";
        let first = crate::test_utils::helm_template_for_release(&chart.files, Some(values), "app");
        first.assert_ok("explicit database credentials");
        let docs = parse_manifest_docs(&first.stdout);
        let first_template = docs_by_kind(&docs, "StatefulSet")[0]["spec"]["template"].clone();
        assert_eq!(
            first_template["spec"]["containers"][0]["env"][2]["valueFrom"]["secretKeyRef"]["name"],
            "database-credentials"
        );
        assert!(docs_by_kind(&docs, "Secret")
            .iter()
            .all(|s| s["data"]["password"].is_null()));
    }

    #[test]
    fn a_package_with_an_embedded_operator_image_overrides_the_carried_tag() {
        let stack = Stack::new("database-stack".into())
            .add(
                alien_core::Postgres::new("database".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let registry = HelmRegistry::built_in();
        let generated = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "database-stack".into(),
            },
        )
        .unwrap();
        let package = |operator_tag: &str| {
            let mut chart = crate::package::apply_package_defaults(
                generated.clone(),
                &crate::package::PackageDefaults {
                    operator_image: Some(crate::package::OperatorImageDefault {
                        repository: "registry.example.com/deployment/operator",
                        tag: operator_tag,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
            // An embedder's product chart carries its own release version as appVersion.
            let metadata = chart.files.get_mut("Chart.yaml").unwrap();
            let mut value: serde_yaml::Value = serde_yaml::from_str(metadata).unwrap();
            value["appVersion"] = "9.9.9".into();
            *metadata = serde_yaml::to_string(&value).unwrap();
            chart
        };
        let chart = package("v3.3.66");
        let render = |tag: &str, digest: &str| {
            let values = format!(
                "postgres:\n  database:\n    enabled: true\n    existingPasswordSecret: database-credentials\n    recordedImage: pgvector/pgvector:pg17-bookworm\nruntime:\n  image:\n    tag: \"{tag}\"\n    digest: \"{digest}\"\n"
            );
            crate::test_utils::helm_template_for_release(&chart.files, Some(&values), "app")
        };
        let operator_image = |tag: &str, digest: &str| {
            let rendered = render(tag, digest);
            rendered.assert_ok("operator tag");
            let docs = parse_manifest_docs(&rendered.stdout);
            let deployment = docs_by_kind(&docs, "Deployment")
                .into_iter()
                .find(|d| {
                    d["spec"]["template"]["spec"]["containers"][0]["image"]
                        .as_str()
                        .is_some_and(|i| i.contains("deployment/operator"))
                })
                .expect("operator deployment");
            deployment["spec"]["template"]["spec"]["containers"][0]["image"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let repository = "registry.example.com/deployment/operator";
        // The package embeds v3.3.66: whatever tag a carried values file holds (an older
        // default from --reuse-values, a newer or custom tag, a digest) gives way to it.
        for carried in [
            "v3.3.65",
            "3.3.65",
            "v3.3.66",
            "v3.4.0",
            "latest",
            "my-build-7",
        ] {
            assert_eq!(
                operator_image(carried, ""),
                format!("{repository}:v3.3.66"),
                "carried tag {carried}"
            );
        }
        // A product chart tags by its own version with a digest. The tag and digest always
        // come from the package; only the repository comes from values (a mirror copies by
        // digest).
        let product = {
            let mut chart = crate::package::apply_package_defaults(
                generated.clone(),
                &crate::package::PackageDefaults {
                    operator_image: Some(crate::package::OperatorImageDefault {
                        repository: "registry.example.com/deployment/operator",
                        tag: "1.4.0@sha256:new",
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
            chart.files.get_mut("values.yaml").unwrap();
            chart
        };
        let product_image = |repository: &str, tag: &str| {
            let values = format!(
                "postgres:\n  database:\n    enabled: true\n    existingPasswordSecret: database-credentials\n    recordedImage: pgvector/pgvector:pg17-bookworm\nruntime:\n  image:\n    repository: \"{repository}\"\n    tag: \"{tag}\"\n"
            );
            let rendered =
                crate::test_utils::helm_template_for_release(&product.files, Some(&values), "app");
            rendered.assert_ok("product operator tag");
            rendered
                .stdout
                .lines()
                .find_map(|l| {
                    l.trim()
                        .strip_prefix("image: ")
                        .filter(|i| i.contains("/operator"))
                        .map(|i| i.trim_matches('"').to_string())
                })
                .expect("operator image")
        };
        assert_eq!(
            product_image(
                "registry.example.com/deployment/operator",
                "1.3.0@sha256:old"
            ),
            "registry.example.com/deployment/operator:1.4.0@sha256:new"
        );
        assert_eq!(
            product_image("mirror.example.com/operator", "1.3.0@sha256:old"),
            "mirror.example.com/operator:1.4.0@sha256:new"
        );
        // `runtime.image.pin` runs exactly the repository and tag given, for a newer or hotfix
        // build of the same repository.
        let pinned_values = "postgres:\n  database:\n    enabled: true\n    existingPasswordSecret: database-credentials\n    recordedImage: pgvector/pgvector:pg17-bookworm\nruntime:\n  image:\n    pin: true\n    repository: \"registry.example.com/deployment/operator\"\n    tag: \"1.4.1@sha256:hotfix\"\n";
        let pinned = crate::test_utils::helm_template_for_release(
            &product.files,
            Some(pinned_values),
            "app",
        );
        pinned.assert_ok("pinned operator image");
        assert!(
            pinned.stdout.contains(
                "image: \"registry.example.com/deployment/operator:1.4.1@sha256:hotfix\""
            ),
            "{}",
            pinned.stdout
        );
        // A chart without an embedded Operator image (a dev build) runs the values as given.
        let rendered = crate::test_utils::helm_template_for_release(
            &generated.files,
            Some("postgres:\n  database:\n    enabled: true\n    existingPasswordSecret: database-credentials\n    recordedImage: pgvector/pgvector:pg17-bookworm\nruntime:\n  image:\n    tag: \"v3.3.65\"\n"),
            "app",
        );
        rendered.assert_ok("dev build");
        assert!(
            rendered.stdout.contains("/operator:v3.3.65"),
            "{}",
            rendered.stdout
        );
    }

    #[test]
    fn postgres_chart_version_does_not_restart_the_database() {
        let stack = Stack::new("database-stack".into())
            .add(
                alien_core::Postgres::new("database".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let registry = HelmRegistry::built_in();
        let mut chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "database-stack".into(),
            },
        )
        .unwrap();
        let values = "postgres:\n  database:\n    enabled: true\n    existingPasswordSecret: database-credentials\n    recordedImage: pgvector/pgvector:pg17-bookworm\n";
        let first = crate::test_utils::helm_template_for_release(&chart.files, Some(values), "app");
        first.assert_ok("database chart");
        let docs = parse_manifest_docs(&first.stdout);
        let first_template = docs_by_kind(&docs, "StatefulSet")[0]["spec"]["template"].clone();
        let metadata = chart.files.get_mut("Chart.yaml").unwrap();
        let mut value: serde_yaml::Value = serde_yaml::from_str(metadata).unwrap();
        value["version"] = "99.0.0".into();
        *metadata = serde_yaml::to_string(&value).unwrap();
        let upgraded =
            crate::test_utils::helm_template_for_release(&chart.files, Some(values), "app");
        upgraded.assert_ok("chart version upgrade");
        let docs = parse_manifest_docs(&upgraded.stdout);
        assert_eq!(
            docs_by_kind(&docs, "StatefulSet")[0]["spec"]["template"],
            first_template
        );
    }

    #[test]
    fn postgres_requires_opt_in_and_preserves_stack_settings_bindings() {
        let stack = Stack::new("database-stack".into())
            .add(
                alien_core::Postgres::new("database".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "database-stack".into(),
            },
        )
        .unwrap();
        let bindings = serde_json::json!({
            "database":{"type":"postgres","service":"external","host":"db.example.com","port":5432,"database":"app","username":"app","password":"existing-password"},
            "bucket":{"type":"storage","service":"s3","bucketName":"existing-bucket"}
        });
        for values in [
            serde_json::json!({
                "infrastructure":null, "stackSettings":{"externalBindings":bindings},
                "postgres":{"database":{"enabled":true,"highAvailability":true,"encryptionKey":"existing-key"}}
            }),
            serde_json::json!({}),
        ] {
            let rendered = crate::test_utils::helm_template_for_release(
                &chart.files,
                Some(&serde_yaml::to_string(&values).unwrap()),
                "app",
            );
            rendered.assert_ok("supplied database");
            let docs = parse_manifest_docs(&rendered.stdout);
            assert!(docs_by_kind(&docs, "StatefulSet").is_empty());
            assert!(docs_by_kind(&docs, "PersistentVolumeClaim")
                .iter()
                .all(|p| !p["metadata"]["name"].as_str().unwrap().contains("-pg-")));
            assert!(docs_by_kind(&docs, "Secret")
                .iter()
                .all(|p| !p["metadata"]["name"].as_str().unwrap().contains("-pg-")));
            if values["stackSettings"].is_object() {
                let settings = docs_by_kind(&docs, "ConfigMap")
                    .into_iter()
                    .find(|d| d["data"]["stack-settings.json"].is_string())
                    .unwrap();
                let settings: serde_json::Value =
                    serde_json::from_str(settings["data"]["stack-settings.json"].as_str().unwrap())
                        .unwrap();
                assert_eq!(settings["externalBindings"], bindings);
            }
        }
    }

    #[test]
    fn postgres_overrides_render_without_cluster_lookups() {
        let stack = Stack::new("database-stack".into())
            .add(
                alien_core::Postgres::new("database".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "database-stack".into(),
            },
        )
        .unwrap();
        for binding in [
            serde_json::json!({"type":"postgres","service":"external","host":"db.example.com","port":5432,"database":"app","username":"app","password":"existing-password"}),
            serde_json::json!({"type":"postgres","service":"external","host":"db.example.com","port":5432,"database":"app","username":"app","password":{"secretRef":{"name":"existing-credentials","key":"password"}}}),
            serde_json::json!({"type":"postgres","service":"aurora","clusterEndpoint":"db.example.com","port":5432,"database":"app","username":"app","passwordSecretArn":"arn:aws:secretsmanager:us-east-1:123456789012:secret:database"}),
            serde_json::json!({"type":"postgres","service":"cloud-sql","host":"db.example.com","port":5432,"database":"app","username":"app","serverCaCertificates":["ca"],"passwordSecretName":"database"}),
            serde_json::json!({"type":"postgres","service":"flexible-server","host":"db.example.com","port":5432,"database":"app","username":"app","passwordSecretUri":"https://example.vault.azure.net/secrets/database"}),
        ] {
            let values =
                serde_yaml::to_string(&serde_json::json!({"infrastructure":{"database":binding}}))
                    .unwrap();
            let rendered =
                crate::test_utils::helm_template_for_release(&chart.files, Some(&values), "app");
            rendered.assert_ok("existing Postgres override");
            let docs = parse_manifest_docs(&rendered.stdout);
            assert!(docs_by_kind(&docs, "StatefulSet").is_empty());
            assert!(docs_by_kind(&docs, "PersistentVolumeClaim")
                .iter()
                .all(|pvc| !pvc["metadata"]["name"].as_str().unwrap().contains("-pg-")));
            let binding_secret = docs_by_kind(&docs, "Secret")
                .into_iter()
                .find(|secret| secret["stringData"]["external-bindings.json"].is_string())
                .unwrap();
            let actual: serde_json::Value = serde_json::from_str(
                binding_secret["stringData"]["external-bindings.json"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(actual["database"], binding);
        }
    }

    #[test]
    fn postgres_names_and_bindings_distinguish_long_release_names() {
        let stack = Stack::new("database-stack".into())
            .add(
                alien_core::Postgres::new("database".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "database-stack".into(),
            },
        )
        .unwrap();
        let mut names = Vec::new();
        for release in [
            "acme-production-installation-one",
            "acme-production-installation-two",
        ] {
            let rendered = crate::test_utils::helm_template_for_release(
                &chart.files,
                Some("postgres:\n  database:\n    enabled: true\n    existingPasswordSecret: existing-credentials\n    recordedImage: pgvector/pgvector:pg17-bookworm\n"),
                release,
            );
            rendered.assert_ok("long database release");
            let docs = parse_manifest_docs(&rendered.stdout);
            let databases = docs_by_kind(&docs, "StatefulSet");
            assert_eq!(databases.len(), 1);
            let database = &databases[0];
            let name = database["metadata"]["name"].as_str().unwrap();
            assert!(name.len() <= 63);
            let pod = &database["spec"]["template"]["spec"];
            assert_eq!(database["spec"]["serviceName"].as_str(), Some(name));
            assert_eq!(
                pod["volumes"][0]["persistentVolumeClaim"]["claimName"].as_str(),
                Some(name)
            );
            let password = pod["containers"][0]["env"]
                .as_sequence()
                .unwrap()
                .iter()
                .find(|env| env["name"] == "POSTGRES_PASSWORD")
                .unwrap();
            assert_eq!(
                password["valueFrom"]["secretKeyRef"]["name"].as_str(),
                Some("existing-credentials")
            );
            for kind in ["PersistentVolumeClaim", "Service"] {
                let matching: Vec<_> = docs_by_kind(&docs, kind)
                    .into_iter()
                    .filter(|doc| doc["metadata"]["name"].as_str() == Some(name))
                    .collect();
                assert_eq!(matching.len(), 1, "{kind} must use database identity");
                if kind == "Service" {
                    assert_eq!(
                        matching[0]["spec"]["selector"],
                        database["spec"]["selector"]["matchLabels"]
                    );
                }
            }
            let operator = docs_by_kind(&docs, "Deployment")
                .into_iter()
                .next()
                .unwrap();
            let defaults = operator["spec"]["template"]["spec"]["containers"][0]["env"]
                .as_sequence()
                .unwrap()
                .iter()
                .find(|env| env["name"] == "CHART_DEFAULT_BINDINGS")
                .unwrap();
            let bindings: serde_json::Value =
                serde_json::from_str(defaults["value"].as_str().unwrap()).unwrap();
            assert_eq!(bindings["database"]["host"], format!("{name}.default.svc"));
            assert_eq!(
                bindings["database"]["password"]["secretKeyRef"]["name"],
                "existing-credentials"
            );
            names.push(name.to_string());
        }
        assert_ne!(
            names[0], names[1],
            "different full release names must not share database resources"
        );
    }

    #[test]
    fn postgres_pods_do_not_match_the_operator_selector() {
        let stack = Stack::new("database-stack".into())
            .add(
                alien_core::Postgres::new("database".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "database-stack".into(),
            },
        )
        .unwrap();
        let rendered = crate::test_utils::helm_template(
            &chart.files,
            Some("postgres:\n  database:\n    enabled: true\n    existingPasswordSecret: existing-credentials\n    recordedImage: pgvector/pgvector:pg17-bookworm\n"),
        );
        rendered.assert_ok("database chart");
        let docs = parse_manifest_docs(&rendered.stdout);
        let database = docs_by_kind(&docs, "StatefulSet")
            .into_iter()
            .next()
            .unwrap();
        let labels = database["spec"]["template"]["metadata"]["labels"]
            .as_mapping()
            .unwrap();
        let operators = docs_by_kind(&docs, "Deployment");
        assert!(!operators.is_empty());
        for operator in operators {
            let selector = operator["spec"]["selector"]["matchLabels"]
                .as_mapping()
                .unwrap();
            assert!(
                !selector
                    .iter()
                    .all(|(key, value)| labels.get(key) == Some(value)),
                "database pod must not match Operator {}",
                operator["metadata"]["name"].as_str().unwrap()
            );
        }
        let selector = database["spec"]["selector"]["matchLabels"]
            .as_mapping()
            .unwrap();
        assert!(selector
            .iter()
            .all(|(key, value)| labels.get(key) == Some(value)));
    }

    #[test]
    fn generated_chart_lints_and_templates() {
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &sample_stack(),
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "sample-stack".to_string(),
            },
        )
        .expect("chart should render");

        let files = chart.files.clone();
        crate::test_utils::helm_lint(&files).assert_ok("helm chart");
        crate::test_utils::helm_template_and_validate(&files, None)
            .assert_ok("helm template registered setup");
        crate::test_utils::helm_template_and_validate(&files, Some(&files["examples/onprem.yaml"]))
            .assert_ok("helm template external-bindings initialize path");
    }

    /// A chart served by the manager pulls the Operator image through the
    /// manager. The pod must name a pull Secret the chart really creates, for
    /// the manager's host, in token and in enrollment mode.
    #[test]
    fn manager_served_chart_pulls_the_operator_with_a_secret_it_creates() {
        use base64::Engine as _;
        let registry = HelmRegistry::built_in();
        let chart = crate::package::apply_package_defaults(
            generate_helm_chart(
                &sample_stack(),
                HelmOptions {
                    registry: &registry,
                    stack_settings: StackSettings::default(),
                    chart_name: "sample-stack".to_string(),
                },
            )
            .expect("chart"),
            &crate::package::PackageDefaults {
                operator_image: Some(crate::package::OperatorImageDefault {
                    repository: "manager.example.test/alien-operator",
                    tag: "v1",
                }),
                registry_pull_secret: true,
                ..Default::default()
            },
        )
        .expect("package defaults");
        let stack_state =
            alien_core::StackState::with_resource_prefix(Platform::Kubernetes, "e2e123".into());
        for (credential, password) in [
            (
                ManagementCredential::Token("ax_deploy_example"),
                "ax_deploy_example",
            ),
            (
                ManagementCredential::EnrollmentCode {
                    code: "ax_enroll_example",
                    audience: "https://manager.example.test",
                },
                "ax_enroll_example",
            ),
        ] {
            let values = render_manager_fetch_values(ManagerFetchHelmValuesOptions {
                deployment_id: "dep_example",
                deployment_name: "prod",
                manager_url: "https://manager.example.test",
                runtime_encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
                credential,
                stack: &sample_stack(),
                stack_state: &stack_state,
                stack_settings: &StackSettings::default(),
                base_platform: None,
                region: None,
                gcp_project_id: None,
                azure_location: None,
            })
            .expect("values should render");
            let rendered = crate::test_utils::helm_template(&chart.files, Some(values.as_str()));
            rendered.assert_ok("manager-served chart");
            let docs = parse_manifest_docs(&rendered.stdout);
            let secrets = docs_by_kind(&docs, "Secret");
            let operator = docs_by_kind(&docs, "Deployment")
                .into_iter()
                .find(|deployment| {
                    deployment["spec"]["template"]["spec"]["containers"][0]["name"].as_str()
                        == Some("operator")
                })
                .expect("Operator Deployment");
            let pod = &operator["spec"]["template"]["spec"];
            assert!(pod["containers"][0]["image"]
                .as_str()
                .unwrap()
                .starts_with("manager.example.test/alien-operator:"));
            let names: Vec<&str> = pod["imagePullSecrets"]
                .as_sequence()
                .unwrap_or_else(|| panic!("{password}: the Operator pod names no pull Secret"))
                .iter()
                .map(|entry| entry["name"].as_str().unwrap())
                .collect();
            assert!(!names.is_empty(), "{password}: no pull Secret");
            for name in names {
                if name == "test-release-registry" {
                    // The Operator creates and refreshes this Secret. A new install never
                    // renders it, so applying the chart again cannot overwrite it.
                    assert!(
                        !secrets
                            .iter()
                            .any(|secret| secret["metadata"]["name"].as_str() == Some(name)),
                        "{password}: the chart renders the Operator's pull Secret"
                    );
                    continue;
                }
                let secret = secrets
                    .iter()
                    .find(|secret| secret["metadata"]["name"].as_str() == Some(name))
                    .unwrap_or_else(|| panic!("{password}: pull Secret {name} is not rendered"));
                assert_eq!(
                    secret["type"].as_str(),
                    Some("kubernetes.io/dockerconfigjson")
                );
                let engine = base64::engine::general_purpose::STANDARD;
                let config: serde_json::Value = serde_json::from_slice(
                    &engine
                        .decode(secret["data"][".dockerconfigjson"].as_str().unwrap())
                        .unwrap(),
                )
                .unwrap();
                let auth = engine
                    .decode(
                        config["auths"]["manager.example.test"]["auth"]
                            .as_str()
                            .unwrap(),
                    )
                    .unwrap();
                assert_eq!(String::from_utf8(auth).unwrap(), format!("prod:{password}"));
            }
        }
    }

    /// A new installation with no enrollment code, token or existing Secret
    /// would start an Operator with no credential and crash-loop until Helm
    /// times out. The chart refuses it, and says why. An upgrade, or an
    /// installation with a credential, still renders.
    #[test]
    fn a_new_installation_without_a_credential_is_refused() {
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &sample_stack(),
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "sample-stack".to_string(),
            },
        )
        .expect("chart");
        let stack_state =
            alien_core::StackState::with_resource_prefix(Platform::Kubernetes, "e2e123".into());
        let enrolled = render_manager_fetch_values(ManagerFetchHelmValuesOptions {
            deployment_id: "dep_example",
            deployment_name: "prod",
            manager_url: "https://manager.example.test",
            runtime_encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            credential: ManagementCredential::EnrollmentCode {
                code: "ax_enroll_example",
                audience: "https://manager.example.test",
            },
            stack: &sample_stack(),
            stack_state: &stack_state,
            stack_settings: &StackSettings::default(),
            base_platform: None,
            region: None,
            gcp_project_id: None,
            azure_location: None,
        })
        .expect("enrolled values should render");
        let without_code = enrolled.replace(
            "  enrollmentCode: 'ax_enroll_example'\n",
            "  enrollmentCode: ''\n",
        );
        assert_ne!(without_code, enrolled, "the values carried the code");

        // New installation, nothing to authenticate with: refused.
        let refused = crate::test_utils::helm_template(&chart.files, Some(without_code.as_str()));
        assert!(
            refused
                .stderr
                .contains("This is a new installation, and no enrollment code or token was given."),
            "{}",
            refused.stderr
        );

        // With a code, with a token, and as an upgrade, it renders.
        crate::test_utils::helm_template(&chart.files, Some(enrolled.as_str()))
            .assert_ok("new installation with a code");
        let with_token = without_code.replace("  token: ''", "  token: 'ax_deploy_example'");
        assert_ne!(with_token, without_code);
        crate::test_utils::helm_template(&chart.files, Some(with_token.as_str()))
            .assert_ok("new installation with a token");
        crate::test_utils::helm_template_as_upgrade(&chart.files, Some(without_code.as_str()))
            .assert_ok("upgrade without a code");
    }

    /// An enrolled Operator upgraded with no code and no token keeps pulling
    /// its image through the pull Secrets it already has. The Pod must keep
    /// referencing them, or the new Pod cannot pull on a node that has not
    /// cached the image.
    #[test]
    fn an_upgrade_without_a_code_keeps_the_registry_pull_secret() {
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &sample_stack(),
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "sample-stack".to_string(),
            },
        )
        .expect("chart");
        let stack_state =
            alien_core::StackState::with_resource_prefix(Platform::Kubernetes, "e2e123".into());
        let enrolled = render_manager_fetch_values(ManagerFetchHelmValuesOptions {
            deployment_id: "dep_example",
            deployment_name: "prod",
            manager_url: "https://manager.example.test",
            runtime_encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            credential: ManagementCredential::EnrollmentCode {
                code: "ax_enroll_example",
                audience: "https://manager.example.test",
            },
            stack: &sample_stack(),
            stack_state: &stack_state,
            stack_settings: &StackSettings::default(),
            base_platform: None,
            region: None,
            gcp_project_id: None,
            azure_location: None,
        })
        .expect("enrolled values should render");
        let with_pull = |values: &str| {
            if values.contains("\n  image:\n") {
                values.replacen(
                    "\n  image:\n",
                    "\n  image:\n    pullWithManagementToken: true\n",
                    1,
                )
            } else {
                format!("{values}\nruntime:\n  image:\n    pullWithManagementToken: true\n")
            }
        };
        let install = with_pull(&enrolled);
        let upgrade = with_pull(&enrolled.replace(
            "  enrollmentCode: 'ax_enroll_example'\n",
            "  enrollmentCode: ''\n",
        ));
        assert_ne!(install, upgrade);

        let registry_secret = |rendered: &crate::test_utils::LinterRun| {
            let docs = parse_manifest_docs(&rendered.stdout);
            let secret = docs_by_kind(&docs, "Secret").into_iter().any(|secret| {
                secret["metadata"]["name"]
                    .as_str()
                    .is_some_and(|name| name.ends_with("-registry"))
            });
            let operator = docs_by_kind(&docs, "Deployment")
                .into_iter()
                .find(|deployment| {
                    deployment["spec"]["template"]["spec"]["containers"][0]["name"].as_str()
                        == Some("operator")
                })
                .expect("Operator Deployment")
                .clone();
            let pod = &operator["spec"]["template"]["spec"];
            let referenced = pod["imagePullSecrets"]
                .as_sequence()
                .is_some_and(|secrets| {
                    secrets.iter().any(|secret| {
                        secret["name"]
                            .as_str()
                            .is_some_and(|name| name.ends_with("-registry"))
                    })
                });
            let env_names: Vec<String> = pod["containers"][0]["env"]
                .as_sequence()
                .unwrap()
                .iter()
                .filter_map(|variable| variable["name"].as_str().map(str::to_string))
                .collect();
            (
                secret,
                referenced,
                env_names.contains(&"OPERATOR_REGISTRY_SECRET".to_string()),
            )
        };
        let first = crate::test_utils::helm_template(&chart.files, Some(install.as_str()));
        first.assert_ok("install with a code");
        // The bootstrap Secret carries the code; `<fullname>-registry` is the Operator's.
        assert_eq!(registry_secret(&first), (false, true, true));
        let upgraded =
            crate::test_utils::helm_template_as_upgrade(&chart.files, Some(upgrade.as_str()));
        upgraded.assert_ok("upgrade without a code");
        // Without cluster access there is no earlier Secret to keep, so none is rendered.
        // The Pod's references stay, so it can pull with the credential the Operator keeps.
        assert_eq!(
            registry_secret(&upgraded),
            (false, true, true),
            "the Pod references the pull Secret and the Operator keeps its own"
        );

        // On a live upgrade the Secret an earlier chart made is kept as it is, and Helm is told
        // never to delete it: the Operator that would recreate it cannot start without it.
        let mut files = chart.files.clone();
        let template = files.get_mut("templates/registry-secret.yaml").unwrap();
        *template = template.replace(
            "lookup \"v1\" \"Secret\" .Release.Namespace (include \"deployment.registrySecretName\" .)",
            "(dict \"metadata\" (dict \"annotations\" (dict \"meta.helm.sh/release-name\" \"test-release\")) \"data\" (dict \".dockerconfigjson\" \"b3BlcmF0b3ItY3JlZGVudGlhbA==\"))",
        );
        let kept = crate::test_utils::helm_template_as_upgrade(&files, Some(upgrade.as_str()));
        kept.assert_ok("upgrade that keeps the registry Secret");
        let docs = parse_manifest_docs(&kept.stdout);
        let registry = docs_by_kind(&docs, "Secret")
            .into_iter()
            .find(|secret| secret["metadata"]["name"] == "test-release-registry")
            .expect("the existing Secret is rendered on upgrade");
        assert_eq!(
            registry["data"][".dockerconfigjson"],
            "b3BlcmF0b3ItY3JlZGVudGlhbA=="
        );
        assert_eq!(
            registry["metadata"]["annotations"]["helm.sh/resource-policy"],
            "keep"
        );
        // The same render as a new install never renders it.
        let fresh = crate::test_utils::helm_template(&files, Some(install.as_str()));
        fresh.assert_ok("fresh install");
        assert!(!docs_by_kind(&parse_manifest_docs(&fresh.stdout), "Secret")
            .iter()
            .any(|secret| secret["metadata"]["name"] == "test-release-registry"));
    }

    /// The Operator enrolls itself only where its daily key survives a Pod
    /// replacement, so the chart tells it whether its data directory persists.
    #[test]
    fn the_operator_is_told_whether_its_data_directory_persists() {
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &sample_stack(),
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "sample-stack".to_string(),
            },
        )
        .expect("chart");
        let values = |persistence: &str| {
            format!(
                "management:\n  token: ax_deploy_example\n  deploymentId: dep_example\nruntime:\n  data:\n    persistence:\n      enabled: {persistence}\n"
            )
        };
        for (persistence, expected) in [("true", "true"), ("false", "false")] {
            let values = values(persistence);
            let rendered = crate::test_utils::helm_template(&chart.files, Some(values.as_str()));
            rendered.assert_ok("operator values");
            let docs = parse_manifest_docs(&rendered.stdout);
            let operator = docs_by_kind(&docs, "Deployment")
                .into_iter()
                .find(|deployment| {
                    deployment["spec"]["template"]["spec"]["containers"][0]["name"].as_str()
                        == Some("operator")
                })
                .expect("Operator Deployment");
            let env: std::collections::HashMap<&str, &str> = operator["spec"]["template"]["spec"]
                ["containers"][0]["env"]
                .as_sequence()
                .unwrap()
                .iter()
                .filter_map(|variable| {
                    Some((variable["name"].as_str()?, variable["value"].as_str()?))
                })
                .collect();
            assert_eq!(
                env.get("OPERATOR_DATA_PERSISTENT"),
                Some(&expected),
                "persistence {persistence}"
            );
        }
    }

    /// An upgrade of an enrolled Operator carries no enrollment code and no
    /// token. The Operator then runs on the daily key stored in its runtime
    /// volume, so the chart must not point it at a credential file that holds
    /// nothing: the Operator refuses to start on an empty token file.
    #[test]
    fn an_upgrade_without_a_code_or_token_points_the_operator_at_no_credential_file() {
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &sample_stack(),
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "sample-stack".to_string(),
            },
        )
        .expect("chart");
        let stack_state =
            alien_core::StackState::with_resource_prefix(Platform::Kubernetes, "e2e123".into());
        let enrolled = render_manager_fetch_values(ManagerFetchHelmValuesOptions {
            deployment_id: "dep_example",
            deployment_name: "prod",
            manager_url: "https://manager.example.test",
            runtime_encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            credential: ManagementCredential::EnrollmentCode {
                code: "ax_enroll_example",
                audience: "https://manager.example.test",
            },
            stack: &sample_stack(),
            stack_state: &stack_state,
            stack_settings: &StackSettings::default(),
            base_platform: None,
            region: None,
            gcp_project_id: None,
            azure_location: None,
        })
        .expect("enrolled values should render");
        let upgrade = enrolled.replace(
            "  enrollmentCode: 'ax_enroll_example'\n",
            "  enrollmentCode: ''\n",
        );
        assert_ne!(upgrade, enrolled, "the values carried the code");
        let rendered =
            crate::test_utils::helm_template_as_upgrade(&chart.files, Some(upgrade.as_str()));
        rendered.assert_ok("upgrade without a code");
        let docs = parse_manifest_docs(&rendered.stdout);
        let operator = docs_by_kind(&docs, "Deployment")
            .into_iter()
            .find(|deployment| {
                deployment["spec"]["template"]["spec"]["containers"][0]["name"].as_str()
                    == Some("operator")
            })
            .expect("Operator Deployment");
        let env: Vec<&str> = operator["spec"]["template"]["spec"]["containers"][0]["env"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(|variable| variable["name"].as_str())
            .collect();
        assert!(!env.contains(&"SYNC_TOKEN_FILE"), "{env:?}");
        assert!(!env.contains(&"OPERATOR_ENROLLMENT_CODE_FILE"), "{env:?}");
    }

    #[test]
    fn enrollment_code_replaces_the_management_token() {
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &sample_stack(),
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "sample-stack".to_string(),
            },
        )
        .expect("chart");
        let stack_state =
            alien_core::StackState::with_resource_prefix(Platform::Kubernetes, "e2e123".into());
        let enrolled = render_manager_fetch_values(ManagerFetchHelmValuesOptions {
            deployment_id: "dep_example",
            deployment_name: "prod",
            manager_url: "https://manager.example.test",
            runtime_encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            credential: ManagementCredential::EnrollmentCode {
                code: "ax_enroll_example",
                audience: "https://manager.example.test",
            },
            stack: &sample_stack(),
            stack_state: &stack_state,
            stack_settings: &StackSettings::default(),
            base_platform: None,
            region: None,
            gcp_project_id: None,
            azure_location: None,
        })
        .expect("enrolled values should render");
        let enrolled = enrolled.as_str();
        let rendered = crate::test_utils::helm_template(&chart.files, Some(enrolled));
        rendered.assert_ok("enrolled chart");
        let docs = parse_manifest_docs(&rendered.stdout);
        let secret = docs_by_kind(&docs, "Secret")
            .into_iter()
            .find(|secret| secret["stringData"]["sync-token"].is_string())
            .expect("release Secret");
        assert!(secret["stringData"]["encryption-key"].is_null());
        assert_eq!(
            secret["stringData"]["enrollment-code"].as_str(),
            Some("ax_enroll_example")
        );
        // An upgrade from a token install must not leave the token stored.
        assert_eq!(secret["stringData"]["sync-token"].as_str(), Some(""));
        let operator = docs_by_kind(&docs, "Deployment")
            .into_iter()
            .find(|deployment| {
                deployment["spec"]["template"]["spec"]["containers"][0]["name"].as_str()
                    == Some("operator")
            })
            .expect("Operator Deployment");
        let container = &operator["spec"]["template"]["spec"]["containers"][0];
        let env: std::collections::HashMap<&str, &str> = container["env"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(|variable| Some((variable["name"].as_str()?, variable["value"].as_str()?)))
            .collect();
        assert_eq!(
            env.get("OPERATOR_ENROLLMENT_CODE_FILE"),
            Some(&"/etc/deployment/secrets/enrollment-code")
        );
        assert_eq!(
            env.get("ALIEN_MANAGER_AUDIENCE"),
            Some(&"https://manager.example.test")
        );
        assert_eq!(env.get("DEPLOYMENT_ID"), Some(&"dep_example"));
        assert!(!env.contains_key("SYNC_TOKEN_FILE"));
        let mount = container["volumeMounts"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|mount| mount["name"].as_str() == Some("management-token"))
            .unwrap();
        assert_eq!(
            mount["mountPath"].as_str(),
            Some("/etc/deployment/secrets/enrollment-code")
        );
        let volume = operator["spec"]["template"]["spec"]["volumes"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|volume| volume["name"].as_str() == Some("management-token"))
            .unwrap();
        assert_eq!(
            volume["secret"]["items"][0]["key"].as_str(),
            Some("enrollment-code")
        );
        assert_eq!(
            volume["secret"]["items"][0]["path"].as_str(),
            Some("enrollment-code")
        );

        // A code needs its audience and deployment, never a token beside it,
        // and persistent storage for the daily key it becomes.
        for refused in [
            enrolled.replace("  audience: 'https://manager.example.test'\n", ""),
            enrolled.replace("deploymentId: 'dep_example'", "deploymentId: null"),
            enrolled.replace("  token: ''", "  token: 'ax_deploy_example'"),
            format!("{enrolled}\nruntime:\n  data:\n    persistence:\n      enabled: false\n"),
        ] {
            assert!(
                !crate::test_utils::helm_template(&chart.files, Some(&refused)).is_ok(),
                "accepted {refused}"
            );
        }
    }

    #[test]
    fn one_registry_value_moves_every_image_and_the_operator_runs_by_digest() {
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let values = format!(
            r#"
global:
  imageRegistry: mirror.site.internal:5000/alien
management:
  token: ax_dg_example
  name: prod
  url: https://manager.example.test
  deploymentId: null
runtime:
  image:
    repository: ghcr.io/vendor/operator
    tag: "1.2.3"
    digest: {digest}
logCollector:
  enabled: true
  mode: nodeAgent
"#
        );
        for (label, chart) in [("chart", sample_product_chart_with_collector(true))] {
            let rendered = crate::test_utils::helm_template(&chart.files, Some(&values));
            rendered.assert_ok(label);
            let mut images = Vec::new();
            for document in serde_yaml::Deserializer::from_str(&rendered.stdout) {
                let document = YamlValue::deserialize(document).expect("valid Kubernetes YAML");
                let pod = match document["kind"].as_str() {
                    Some("Pod") => &document["spec"],
                    Some(_) => &document["spec"]["template"]["spec"],
                    None => continue,
                };
                for key in ["containers", "initContainers"] {
                    for container in pod[key].as_sequence().into_iter().flatten() {
                        images.push(container["image"].as_str().unwrap().to_string());
                    }
                }
            }
            assert!(images.len() >= 2, "{label}: {images:?}");
            for image in &images {
                assert!(
                    image.starts_with("mirror.site.internal:5000/alien/"),
                    "{label}: {image} does not come from the mirror"
                );
            }
            assert!(
                images.contains(&format!(
                    "mirror.site.internal:5000/alien/vendor/operator@{digest}"
                )),
                "{label}: the Operator runs by digest from the mirror: {images:?}"
            );
        }
    }

    #[test]
    fn log_collector_and_metrics_server_pull_with_the_install_pull_secrets() {
        // With a private mirror every rewritten image needs the pull Secret.
        let values = r#"
management:
  token: ax_dg_example
  name: prod
  url: https://manager.example.test
  deploymentId: null
runtime:
  imagePullSecrets:
    - name: site-registry
logCollector:
  enabled: true
  mode: nodeAgent
clusterBootstrap:
  metricsServer:
    enabled: true
"#;
        let chart = sample_product_chart();
        let rendered = crate::test_utils::helm_template(&chart.files, Some(values));
        rendered.assert_ok("pull secrets");
        let mut checked = Vec::new();
        for doc in parse_manifest_docs(&rendered.stdout) {
            let name = doc["metadata"]["name"].as_str().unwrap_or_default();
            if !matches!(yaml_str(&doc, "kind"), Some("DaemonSet" | "Deployment"))
                || !(yaml_str(&doc, "kind") == Some("DaemonSet") || name == "metrics-server")
            {
                continue;
            }
            let secrets: Vec<&str> = doc["spec"]["template"]["spec"]["imagePullSecrets"]
                .as_sequence()
                .map(|s| s.iter().filter_map(|s| s["name"].as_str()).collect())
                .unwrap_or_default();
            assert!(
                secrets.contains(&"site-registry"),
                "{name} lacks the pull Secret"
            );
            checked.push(name.to_string());
        }
        assert_eq!(checked.len(), 2, "expected both workloads: {checked:?}");
    }

    #[test]
    fn cleanup_hooks_pull_with_the_install_pull_secrets() {
        // A site whose registry needs a password installs with a pull Secret;
        // the uninstall and upgrade hooks pull the cleanup image from the same
        // registry, so `helm uninstall` hangs if they don't carry it.
        let values = r#"
management:
  token: ax_dg_example
  name: prod
  url: https://manager.example.test
  deploymentId: null
runtime:
  imagePullSecrets:
    - name: site-registry
  cleanup:
    onUninstall:
      image:
        repository: registry.site.internal/vendor/alpine/k8s
        tag: "1.32.0"
"#;
        let registry = HelmRegistry::built_in();
        let plain = generate_helm_chart(
            &sample_stack(),
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "sample-stack".to_string(),
            },
        )
        .expect("chart");
        for (label, chart) in [("chart", plain), ("product chart", sample_product_chart())] {
            let rendered = crate::test_utils::helm_template(&chart.files, Some(values));
            rendered.assert_ok(label);
            let mut cleanup_pods = 0;
            for document in serde_yaml::Deserializer::from_str(&rendered.stdout) {
                let document = YamlValue::deserialize(document).expect("valid Kubernetes YAML");
                let pod = match document["kind"].as_str() {
                    Some("Pod") => &document["spec"],
                    Some(_) => &document["spec"]["template"]["spec"],
                    None => continue,
                };
                let runs_cleanup_image =
                    pod["containers"].as_sequence().is_some_and(|containers| {
                        containers.iter().any(|container| {
                            container["image"]
                                .as_str()
                                .is_some_and(|image| image.starts_with("registry.site.internal/"))
                        })
                    });
                if !runs_cleanup_image {
                    continue;
                }
                cleanup_pods += 1;
                let secrets: Vec<&str> = pod["imagePullSecrets"]
                    .as_sequence()
                    .map(|secrets| secrets.iter().filter_map(|s| s["name"].as_str()).collect())
                    .unwrap_or_default();
                assert!(
                    secrets.contains(&"site-registry"),
                    "{label}: {} {} runs the cleanup image without the pull Secret",
                    document["kind"].as_str().unwrap_or_default(),
                    document["metadata"]["name"].as_str().unwrap_or_default()
                );
            }
            assert!(cleanup_pods > 0, "{label} rendered no cleanup hooks");
        }
    }

    /// The operator Deployment's pod template and the setup release file the
    /// chart's config ConfigMap carries, from a rendered chart.
    fn rendered_operator_pod_and_release_file(
        chart: &HelmChart,
    ) -> (serde_json::Value, Option<String>) {
        let values = r#"
management:
  token: ax_dg_example
  name: prod
  url: https://manager.example.test
  deploymentId: null
"#;
        let rendered = crate::test_utils::helm_template(&chart.files, Some(values));
        rendered.assert_ok("operator pod render");
        let documents: Vec<serde_json::Value> =
            serde_yaml::Deserializer::from_str(&rendered.stdout)
                .map(|document| {
                    serde_json::to_value(YamlValue::deserialize(document).expect("valid YAML"))
                        .unwrap()
                })
                .collect();
        let pod = documents
            .iter()
            .find(|d| {
                d["kind"] == "Deployment"
                    && d["spec"]["template"]["spec"]["containers"]
                        .as_array()
                        .is_some_and(|containers| {
                            containers.iter().any(|c| {
                                c["env"].as_array().is_some_and(|env| {
                                    env.iter().any(|v| v["name"] == "OPERATOR_HELM_RELEASE")
                                })
                            })
                        })
            })
            .expect("operator Deployment")["spec"]["template"]
            .clone();
        let release_file = documents
            .iter()
            .find_map(|d| d["data"]["stack-settings.json"].is_string().then(|| d))
            .and_then(|d| d["data"]["setup-release-id"].as_str().map(str::to_string));
        (pod, release_file)
    }

    #[test]
    fn operator_carries_the_setup_the_chart_was_built_for_without_restarting_per_release() {
        let packaged = |release_id, fingerprint| {
            crate::apply_package_defaults(
                sample_product_chart(),
                &crate::PackageDefaults {
                    version: Some("1.5.0"),
                    management_url: None,
                    operator_image: None,
                    log_collector: None,
                    registry_pull_secret: false,
                    setup: Some(crate::SetupDefault {
                        release_id,
                        target: "helm",
                        fingerprint,
                        fingerprint_version: 3,
                    }),
                },
            )
            .expect("package defaults")
        };

        let (pod_2, file_2) =
            rendered_operator_pod_and_release_file(&packaged("rel_2", "sha256:abc"));
        let env: crate::test_utils::LinterFiles = pod_2["spec"]["containers"][0]["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                (
                    v["name"].as_str().unwrap().to_string(),
                    v["value"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        assert_eq!(env["OPERATOR_SETUP_TARGET"], "helm");
        assert_eq!(env["OPERATOR_SETUP_FINGERPRINT"], "sha256:abc");
        assert_eq!(env["OPERATOR_SETUP_FINGERPRINT_VERSION"], "3");
        assert_eq!(
            env["OPERATOR_SETUP_RELEASE_FILE"],
            "/etc/deployment/config/setup-release-id"
        );
        assert_eq!(file_2.as_deref(), Some("rel_2"));

        // A new release with the same setup changes the release file only: the
        // pod template, and so the running Operator, stays as it is.
        let (pod_3, file_3) =
            rendered_operator_pod_and_release_file(&packaged("rel_3", "sha256:abc"));
        assert_eq!(file_3.as_deref(), Some("rel_3"));
        assert_eq!(
            pod_2, pod_3,
            "the same setup must not change the pod template"
        );

        // A changed setup changes the pod template and restarts the Operator.
        let (pod_4, _) = rendered_operator_pod_and_release_file(&packaged("rel_4", "sha256:def"));
        assert_ne!(pod_2, pod_4);

        // A chart built without a setup carries none of it.
        let without = crate::apply_package_defaults(
            sample_product_chart(),
            &crate::PackageDefaults {
                version: Some("1.5.0"),
                management_url: None,
                operator_image: None,
                log_collector: None,
                registry_pull_secret: false,
                setup: None,
            },
        )
        .expect("package defaults");
        let (pod, file) = rendered_operator_pod_and_release_file(&without);
        assert!(file.is_none());
        assert!(!serde_json::to_string(&pod)
            .unwrap()
            .contains("OPERATOR_SETUP_FINGERPRINT"));
        let chart_yaml = &without
            .files
            .iter()
            .find(|(path, _)| path.as_str() == "Chart.yaml")
            .expect("Chart.yaml")
            .1;
        assert!(chart_yaml.contains("alien.dev/remote-operator-lifecycle"));
    }

    #[test]
    fn helm_setup_inputs_reach_operator_through_a_secret() {
        let chart = sample_product_chart();
        let values = r#"
management:
  token: ax_dg_example
  name: prod
  url: https://manager.example.test
  deploymentId: null
inputValues:
  ingestUrl: https://ingest.example.test
  enabled: true
  namespaces:
    - production
"#;
        let rendered = crate::test_utils::helm_template(&chart.files, Some(values));
        rendered.assert_ok("Helm setup inputs render");
        let documents = serde_yaml::Deserializer::from_str(&rendered.stdout)
            .map(|document| YamlValue::deserialize(document).expect("valid Kubernetes YAML"))
            .collect::<Vec<_>>();
        let secret = documents
            .iter()
            .find(|document| document["kind"] == "Secret")
            .expect("setup Secret");
        let input_values: serde_json::Value = serde_json::from_str(
            secret["stringData"]["input-values.json"]
                .as_str()
                .expect("input values are in the Secret"),
        )
        .expect("JSON input values");
        assert_eq!(
            input_values,
            serde_json::json!({
                "ingestUrl": "https://ingest.example.test",
                "enabled": true,
                "namespaces": ["production"]
            })
        );
        let configmap = documents
            .iter()
            .find(|document| document["kind"] == "ConfigMap")
            .expect("runtime ConfigMap");
        assert!(configmap["data"].as_mapping().is_some_and(|data| {
            data.keys()
                .all(|key| key.as_str() != Some("input-values.json"))
        }));
        let operator = documents
            .iter()
            .find(|document| document["kind"] == "Deployment")
            .expect("Operator Deployment");
        assert!(
            operator["spec"]["template"]["metadata"]["annotations"]["checksum/input-values"]
                .is_null()
        );
        let credential_checksum = operator["spec"]["template"]["metadata"]["annotations"]
            ["checksum/management-credential"]
            .as_str()
            .expect("management credential checksum");
        let rotated_values = values.replace("ax_dg_example", "ax_dg_rotated");
        let rotated = crate::test_utils::helm_template(&chart.files, Some(&rotated_values));
        rotated.assert_ok("Helm credential rotation renders");
        let rotated_operator = serde_yaml::Deserializer::from_str(&rotated.stdout)
            .map(|document| YamlValue::deserialize(document).expect("valid Kubernetes YAML"))
            .find(|document| document["kind"] == "Deployment")
            .expect("rotated Operator Deployment");
        assert_ne!(
            credential_checksum,
            rotated_operator["spec"]["template"]["metadata"]["annotations"]
                ["checksum/management-credential"]
                .as_str()
                .expect("rotated management credential checksum"),
            "changing the Helm management credential must roll the Operator"
        );
        let container = &operator["spec"]["template"]["spec"]["containers"][0];
        assert!(container["env"].as_sequence().is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry["name"] == "STACK_INPUT_VALUES_FILE"
                    && entry["value"] == "/etc/deployment/input-values/input-values.json"
            })
        }));
        assert!(container["volumeMounts"]
            .as_sequence()
            .is_some_and(|mounts| {
                mounts.iter().any(|mount| {
                    mount["name"] == "input-values"
                        && mount["mountPath"] == "/etc/deployment/input-values"
                        && mount["readOnly"].as_bool() == Some(true)
                })
            }));
    }

    #[test]
    fn helm_mounts_precreated_external_bindings_secret() {
        let chart = sample_product_chart();
        let values = r#"
management:
  token: ax_dg_example
  name: prod
  url: https://manager.example.test
infrastructureExistingSecret: customer-bindings
"#;
        let rendered = crate::test_utils::helm_template(&chart.files, Some(values));
        rendered.assert_ok("Helm existing bindings Secret render");
        let documents = serde_yaml::Deserializer::from_str(&rendered.stdout)
            .map(|document| YamlValue::deserialize(document).expect("valid Kubernetes YAML"))
            .collect::<Vec<_>>();
        let operator = documents
            .iter()
            .find(|document| document["kind"] == "Deployment")
            .expect("Operator Deployment");
        let pod = &operator["spec"]["template"]["spec"];
        assert!(pod["volumes"].as_sequence().is_some_and(|volumes| {
            volumes.iter().any(|volume| {
                volume["name"] == "external-bindings"
                    && volume["secret"]["secretName"] == "customer-bindings"
            })
        }));
        let container = &pod["containers"][0];
        assert!(container["env"].as_sequence().is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry["name"] == "EXTERNAL_BINDINGS_FILE"
                    && entry["value"] == "/etc/deployment/secrets/external-bindings.json"
            })
        }));
        assert!(container["volumeMounts"]
            .as_sequence()
            .is_some_and(|mounts| {
                mounts.iter().any(|mount| {
                    mount["name"] == "external-bindings"
                        && mount["mountPath"] == "/etc/deployment/secrets/external-bindings.json"
                })
            }));
    }

    #[test]
    fn conditional_inputs_are_validated_and_omitted_by_helm() {
        for developer_controller in [false, true] {
            conditional_helm_inputs_for_provider(developer_controller);
        }
    }

    fn conditional_helm_inputs_for_provider(developer_controller: bool) {
        let inputs = serde_json::from_value(serde_json::json!([
            {"id":"bucket", "kind":"string", "required":true, "providedBy":["deployer"], "label":"Bucket", "description":"Snapshot bucket", "when":{"input":"enabled","equals":true}, "validation":{"minLength":3}},
            {"id":"enabled", "kind":"boolean", "required":true, "providedBy":if developer_controller { vec!["developer", "deployer"] } else { vec!["deployer"] }, "label":"Enabled", "description":"Enable snapshots", "default":{"type":"boolean","value":true}}
        ])).unwrap();
        let stack = Stack::new("conditional-inputs".into())
            .inputs(inputs)
            .build();
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "conditional-inputs".into(),
            },
        )
        .unwrap();
        crate::test_utils::helm_lint(&chart.files).assert_ok("conditional chart defaults");
        let base = "management:\n  token: ax_test\n  name: test\n  url: https://manager.example.test\n  deploymentId: null\n";
        let rendered = crate::test_utils::helm_template(
            &chart.files,
            Some(&format!(
                "{base}inputValues:\n  enabled: false\n  bucket: 42\n"
            )),
        );
        rendered.assert_ok("inactive malformed value is ignored");
        let documents: Vec<YamlValue> = serde_yaml::Deserializer::from_str(&rendered.stdout)
            .map(|document| YamlValue::deserialize(document).unwrap())
            .collect();
        let values = documents
            .iter()
            .find_map(|document| document["stringData"]["input-values.json"].as_str());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(values.expect("registered input values"))
                .unwrap(),
            serde_json::json!({"enabled":false})
        );
        for input_values in [
            "enabled: true",
            "enabled: true\n  bucket: ''",
            "enabled: true\n  bucket: 42",
        ] {
            let rendered = crate::test_utils::helm_template(
                &chart.files,
                Some(&format!("{base}inputValues:\n  {input_values}\n")),
            );
            assert!(
                !rendered.is_ok(),
                "invalid active input accepted: {input_values}"
            );
            assert!(rendered.stderr.contains("bucket"), "{}", rendered.stderr);
        }
        let rendered = crate::test_utils::helm_template(
            &chart.files,
            Some(&format!("{base}inputValues:\n  bucket: snapshots\n")),
        );
        rendered.assert_ok("boolean default activates valid input");
        let documents: Vec<YamlValue> = serde_yaml::Deserializer::from_str(&rendered.stdout)
            .map(|document| YamlValue::deserialize(document).unwrap())
            .collect();
        let registered = documents
            .iter()
            .find_map(|document| document["stringData"]["input-values.json"].as_str())
            .unwrap();
        let registered: serde_json::Value = serde_json::from_str(registered).unwrap();
        assert_eq!(registered["bucket"], "snapshots");
        assert!(registered.get("enabled").is_none());
    }

    #[test]
    fn helm_unconditional_defaults_are_not_registered() {
        let registry = HelmRegistry::built_in();
        for default in ["us-east-1", "us-west-2"] {
            let input = serde_json::from_value(serde_json::json!({
                "id":"region", "kind":"string", "required":true,
                "providedBy":["deployer"], "label":"Region", "description":"Service region",
                "default":{"type":"string","value":default}
            }))
            .unwrap();
            let stack = Stack::new("default-inputs".into())
                .inputs(vec![input])
                .build();
            let mut chart = generate_helm_chart(
                &stack,
                HelmOptions {
                    registry: &registry,
                    stack_settings: StackSettings::default(),
                    chart_name: "default-inputs".into(),
                },
            )
            .unwrap();
            let values = "management:\n  token: ax_test\n  name: test\n  url: https://manager.example.test\n  deploymentId: dep_test\n";
            let rendered = crate::test_utils::helm_template(&chart.files, Some(values));
            rendered.assert_ok("unconditional default install");
            let documents: Vec<YamlValue> = serde_yaml::Deserializer::from_str(&rendered.stdout)
                .map(|document| YamlValue::deserialize(document).unwrap())
                .collect();
            assert!(
                documents
                    .iter()
                    .all(|document| document["stringData"]["input-values.json"].is_null()),
                "defaults must remain release-owned, not registered as deployer answers"
            );
            let secret = chart.files.get_mut("templates/secret.yaml").unwrap();
            *secret = secret.replace(".Release.IsUpgrade", "true").replace(
                "lookup \"v1\" \"Secret\" .Release.Namespace (include \"deployment.fullname\" .)",
                "(dict \"data\" (dict \"input-values.json\" (b64enc \"{}\")))",
            );
            crate::test_utils::helm_template(&chart.files, Some(values))
                .assert_ok("changing an unprovided default must not block upgrade");
        }
    }

    #[test]
    fn helm_upgrade_normalizes_legacy_input_defaults() {
        let stack = Stack::new("upgrade-inputs".into())
            .inputs(vec![
                alien_core::StackInputDefinition::deployer_boolean(
                    "enabled",
                    "Enabled",
                    "Enable feature",
                    Some(true),
                ),
                serde_json::from_value(serde_json::json!({
                    "id": "bucket", "kind": "string", "providedBy": ["deployer"],
                    "required": true, "label": "Bucket", "description": "Snapshot bucket",
                    "when": {"input": "enabled", "equals": true}
                }))
                .unwrap(),
            ])
            .build();
        let registry = HelmRegistry::built_in();
        let mut chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "upgrade-inputs".into(),
            },
        )
        .unwrap();
        // Supply the installed Secret in place of the live lookup while Helm
        // executes the generated upgrade guard and the rest of the chart.
        let secret = chart.files.get_mut("templates/secret.yaml").unwrap();
        *secret = secret.replace(".Release.IsUpgrade", "true").replace(
            "lookup \"v1\" \"Secret\" .Release.Namespace (include \"deployment.fullname\" .)",
            "(dict \"data\" (dict \"input-values.json\" (b64enc \"{}\")))",
        );
        let base = "management:\n  token: ax_test\n  name: test\n  url: https://manager.example.test\n  deploymentId: dep_test\n";
        crate::test_utils::helm_template(&chart.files, Some(base))
            .assert_ok("legacy omitted defaults survive upgrade");
        let changed = crate::test_utils::helm_template(
            &chart.files,
            Some(&format!("{base}inputValues:\n  enabled: false\n")),
        );
        assert!(!changed.is_ok());
        assert!(
            changed.stderr.contains("inputValues cannot change"),
            "{}",
            changed.stderr
        );
    }

    #[test]
    fn helm_rejects_unknown_or_wrongly_typed_deployer_inputs() {
        let stack = Stack::new("input-stack".to_string())
            .inputs(vec![alien_core::StackInputDefinition {
                id: "ingestUrl".to_string(),
                kind: alien_core::StackInputKind::String,
                when: None,
                provided_by: vec![alien_core::StackInputProvider::Deployer],
                required: true,
                label: "Ingest URL".to_string(),
                description: "Ingest endpoint".to_string(),
                placeholder: None,
                default: None,
                platforms: Some(vec![Platform::Kubernetes]),
                validation: Some(alien_core::StackInputValidation {
                    min_length: None,
                    max_length: None,
                    pattern: None,
                    format: Some("url".to_string()),
                    min: None,
                    max: None,
                    values: None,
                    min_items: None,
                    max_items: None,
                }),
                generate: None,
                env: Vec::new(),
            }])
            .build();
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "input-stack".to_string(),
            },
        )
        .expect("chart");
        crate::test_utils::helm_lint(&chart.files).assert_ok("lint chart defaults");
        let values = "management:\n  token: ax_test\n  name: test\n  url: https://manager.example.test\n  deploymentId: null\ninputValues:\n  ingestUrl: https://ingest.example.test\n";
        crate::test_utils::helm_template(&chart.files, Some(values))
            .assert_ok("valid input values");
        let registered = values
            .replace("  deploymentId: null", "  deploymentId: dep_existing")
            .replace(
                "inputValues:\n  ingestUrl: https://ingest.example.test\n",
                "",
            );
        crate::test_utils::helm_template(&chart.files, Some(&registered))
            .assert_ok("registered deployment keeps its stored inputs");
        let captured_endpoint = values.replace(
            "  url: https://manager.example.test",
            "  defaultUrl: https://manager.example.test",
        );
        crate::test_utils::helm_template(&chart.files, Some(&captured_endpoint))
            .assert_ok("bootstrap with captured management endpoint");
        let missing_inputs = values.replace("  ingestUrl: https://ingest.example.test\n", "");
        for invalid in [
            captured_endpoint.replace("  ingestUrl: https://ingest.example.test\n", ""),
            missing_inputs.clone(),
            values.replace("ingestUrl: https://ingest.example.test", "ingestUrl: 42"),
            values.replace(
                "ingestUrl: https://ingest.example.test",
                "ingestUrl: not-a-url",
            ),
            values.replace("ingestUrl:", "ingestUrll:"),
        ] {
            let rendered = crate::test_utils::helm_template(&chart.files, Some(&invalid));
            assert!(
                !rendered.is_ok(),
                "Helm accepted invalid input values: {invalid}"
            );
            assert!(
                rendered
                    .stderr
                    .contains("values don't meet the specifications"),
                "{}",
                rendered.stderr
            );
        }
    }

    #[test]
    fn deployer_secret_notes_do_not_repeat_an_optional_label() {
        let secret = |id: &str, label: &str, required: bool| alien_core::StackInputDefinition {
            id: id.to_string(),
            kind: alien_core::StackInputKind::Secret,
            when: None,
            provided_by: vec![alien_core::StackInputProvider::Deployer],
            required,
            label: label.to_string(),
            description: String::new(),
            placeholder: None,
            default: None,
            platforms: None,
            validation: None,
            generate: None,
            env: Vec::new(),
        };
        let stack = Stack::new("input-stack".to_string())
            .inputs(vec![
                secret("licenseKey", "License key", false),
                secret(
                    "githubApp",
                    "Existing GitHub App credentials (optional)",
                    false,
                ),
            ])
            .build();
        let notes = deployer_secret_notes_tpl(&stack).expect("notes");
        assert!(
            notes.contains("  - License key (optional): deployer-secrets"),
            "{notes}"
        );
        assert!(
            notes.contains("  - Existing GitHub App credentials (optional): deployer-secrets"),
            "{notes}"
        );
        assert!(!notes.contains("(optional) (optional)"), "{notes}");
    }

    #[test]
    fn deployer_secrets_are_kubernetes_secrets_not_helm_values() {
        let secret = |id: &str, label: &str, required: bool| alien_core::StackInputDefinition {
            id: id.to_string(),
            kind: alien_core::StackInputKind::Secret,
            when: None,
            provided_by: vec![alien_core::StackInputProvider::Deployer],
            required,
            label: label.to_string(),
            description: String::new(),
            placeholder: None,
            default: None,
            platforms: None,
            validation: None,
            generate: None,
            env: Vec::new(),
        };
        let stack = Stack::new("input-stack".to_string())
            .inputs(vec![
                secret("databasePassword", "Database password", true),
                secret("licenseKey", "License key", false),
                secret(
                    "githubApp",
                    "Existing GitHub App credentials (optional)",
                    false,
                ),
            ])
            .build();
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &stack,
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "input-stack".to_string(),
            },
        )
        .expect("chart");
        crate::test_utils::helm_lint(&chart.files).assert_ok("lint chart defaults");

        // A required deployer secret is not a required Helm value: the
        // bootstrap installs without it.
        let values = "management:\n  token: ax_test\n  name: test\n  url: https://manager.example.test\n  deploymentId: null\n";
        crate::test_utils::helm_template(&chart.files, Some(values))
            .assert_ok("install without deployer secret values");
        let rendered = crate::test_utils::helm_render_notes(&chart.files, values, "shop", "apps");
        rendered.assert_ok("install notes");
        let notes = &rendered.stdout;
        assert!(notes.contains("namespace apps"), "{notes}");
        assert!(
            notes.contains("Database password (required; workloads that read it wait until it exists): deployer-secrets vault key database-password"),
            "{notes}"
        );
        assert!(
            notes.contains("License key (optional): deployer-secrets vault key license-key"),
            "{notes}"
        );
        assert!(
            notes
                .contains("Existing GitHub App credentials (optional): deployer-secrets vault key"),
            "{notes}"
        );
        assert!(!notes.contains("(optional) (optional)"), "{notes}");
        assert!(
            notes.contains("kubectl create secret generic <name> --namespace apps --from-literal=value='<VALUE>'"),
            "{notes}"
        );

        // Helm values cannot carry the value.
        let with_value = format!("{values}inputValues:\n  databasePassword: hunter2\n");
        let rendered = crate::test_utils::helm_template(&chart.files, Some(&with_value));
        assert!(!rendered.is_ok(), "Helm accepted a deployer secret value");
        assert!(
            rendered
                .stderr
                .contains("values don't meet the specifications"),
            "{}",
            rendered.stderr
        );
    }

    fn sample_chart_files() -> crate::test_utils::LinterFiles {
        let registry = HelmRegistry::built_in();
        generate_helm_chart(
            &sample_stack(),
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "sample".to_string(),
            },
        )
        .expect("chart")
        .files
    }

    fn network_policy_of(files: &crate::test_utils::LinterFiles, extra: &str) -> serde_yaml::Value {
        use serde::Deserialize;
        let values = format!(
            "management:\n  token: test-credential\n  url: https://manager.example.test\nruntime:\n  networkPolicy:\n    enabled: true\n{extra}"
        );
        let rendered = crate::test_utils::helm_template(files, Some(&values));
        rendered.assert_ok("network policy");
        let documents: Vec<serde_yaml::Value> =
            serde_yaml::Deserializer::from_str(&rendered.stdout)
                .map(|document| serde_yaml::Value::deserialize(document).unwrap())
                .collect();
        documents
            .into_iter()
            .find(|document| document["kind"] == "NetworkPolicy")
            .expect("the chart renders a NetworkPolicy")
    }

    /// `helm upgrade --reuse-values` renders this chart with the values an earlier chart
    /// shipped as its defaults. Keys added since are missing from them; the chart must not
    /// crash on that. The fixtures are the values.yaml an earlier release generated for the
    /// same stack.
    #[test]
    fn the_chart_renders_with_the_defaults_of_earlier_releases() {
        let mut files = sample_chart_files();
        let enrolled = "management:\n  enrollmentCode: test-code\n  audience: test-audience\n  deploymentId: dp_test\n  url: https://manager.example.test\n";
        let token = "management:\n  token: test-credential\n  url: https://manager.example.test\n";
        let restricted =
            format!("{token}runtime:\n  networkPolicy:\n    enabled: true\n    mode: restricted\n");
        for (name, defaults) in [
            (
                "v3.3.31",
                include_str!("../tests/fixtures/values-v3.3.31.yaml"),
            ),
            (
                "v3.3.65",
                include_str!("../tests/fixtures/values-v3.3.65.yaml"),
            ),
        ] {
            files.insert("values.yaml".to_string(), defaults.to_string());
            for (mode, values) in [
                ("token", token.to_string()),
                ("enrolled", enrolled.to_string()),
                ("restricted network policy", restricted.clone()),
            ] {
                let rendered = crate::test_utils::helm_template(&files, Some(&values));
                rendered.assert_ok(&format!("{name} defaults, {mode}"));
                if mode == "restricted network policy" {
                    // DNS keeps working when the carried defaults have no dns block.
                    assert!(rendered.stdout.contains("k8s-app: kube-dns"), "{name}");
                    assert!(
                        rendered
                            .stdout
                            .contains("kubernetes.io/metadata.name: kube-system"),
                        "{name}"
                    );
                }
            }
        }
    }

    #[test]
    fn an_http_management_url_still_installs_and_is_warned_about_in_the_notes() {
        let files = sample_chart_files();
        let values = |url: &str| format!("management:\n  token: test-credential\n  url: {url}\n");
        let http = values("http://manager.example.test:8080");
        // The chart never fails on the scheme: existing installs and GitOps renders keep working.
        crate::test_utils::helm_template(&files, Some(&http)).assert_ok("http url install");
        let notes = crate::test_utils::helm_render_notes(&files, &http, "shop", "apps");
        notes.assert_ok("http url notes");
        assert!(notes.stdout.contains("is not https"), "{}", notes.stdout);
        assert!(
            notes.stdout.contains("http://manager.example.test:8080"),
            "{}",
            notes.stdout
        );

        let https = values("https://manager.example.test");
        let notes = crate::test_utils::helm_render_notes(&files, &https, "shop", "apps");
        notes.assert_ok("https url notes");
        assert!(!notes.stdout.contains("not https"), "{}", notes.stdout);
    }

    #[test]
    fn the_operator_network_policy_stays_open_unless_restricted_is_chosen() {
        let files = sample_chart_files();
        let allow_all = serde_yaml::from_str::<serde_yaml::Value>("[{}]").unwrap();
        // Today's behavior, unchanged: an existing `enabled: true` install keeps allow-all.
        let open = network_policy_of(&files, "");
        assert_eq!(open["spec"]["ingress"], allow_all);
        assert_eq!(open["spec"]["egress"], allow_all);
        assert_eq!(network_policy_of(&files, "    mode: open\n"), open);

        let restricted = network_policy_of(&files, "    mode: restricted\n");
        for direction in ["ingress", "egress"] {
            for rule in restricted["spec"][direction].as_sequence().unwrap() {
                assert!(
                    !rule.as_mapping().unwrap().is_empty(),
                    "{direction} allows everything"
                );
            }
        }
        assert_eq!(restricted["spec"]["ingress"][0]["ports"][0]["port"], 8080);
        let ports: Vec<u64> = restricted["spec"]["egress"]
            .as_sequence()
            .unwrap()
            .iter()
            .flat_map(|rule| rule["ports"].as_sequence().unwrap().iter())
            .map(|port| port["port"].as_u64().unwrap())
            .collect();
        assert_eq!(ports, [53, 53, 443, 6443]);

        // DNS names the DNS Pods, plus the DNS address on clusters without one.
        let dns = network_policy_of(
            &files,
            "    mode: restricted\n    dns:\n      clusterIPs: [\"172.20.0.10\"]\n",
        );
        assert_eq!(
            dns["spec"]["egress"][0]["to"][0]["podSelector"]["matchLabels"]["k8s-app"],
            "kube-dns"
        );
        assert_eq!(
            dns["spec"]["egress"][0]["to"][1]["ipBlock"]["cidr"],
            "172.20.0.10/32"
        );

        // Binding ports and extra rules come from values.
        let extra = network_policy_of(
            &files,
            "    mode: restricted\n    egress:\n      ports: [443, 5432]\n      extraRules:\n        - ports:\n            - protocol: TCP\n              port: 6379\n",
        );
        let egress = extra["spec"]["egress"].as_sequence().unwrap();
        assert_eq!(egress[1]["ports"][1]["port"], 5432);
        assert_eq!(egress.last().unwrap()["ports"][0]["port"], 6379);

        // An unknown mode is refused by the schema.
        let bad = crate::test_utils::helm_template(
            &files,
            Some("management:\n  token: test-credential\nruntime:\n  networkPolicy:\n    enabled: true\n    mode: strict\n"),
        );
        assert!(!bad.is_ok());
    }

    #[test]
    fn every_pod_that_sets_an_fs_group_keeps_file_modes_across_restarts() {
        let files = sample_chart_files();
        let values = "management:\n  token: test-credential\n  url: https://manager.example.com\n";
        let rendered = crate::test_utils::helm_template(&files, Some(values));
        rendered.assert_ok("default values");
        let mut seen = 0;
        for doc in serde_yaml::Deserializer::from_str(&rendered.stdout) {
            let doc = serde_yaml::Value::deserialize(doc).unwrap();
            let pod = &doc["spec"]["template"]["spec"]["securityContext"];
            if pod["fsGroup"].is_null() {
                continue;
            }
            seen += 1;
            assert_eq!(
                pod["fsGroupChangePolicy"],
                "OnRootMismatch",
                "{} {}",
                doc["kind"].as_str().unwrap_or_default(),
                doc["metadata"]["name"].as_str().unwrap_or_default()
            );
        }
        assert!(seen > 0, "expected a pod with an fsGroup in the chart");
    }

    #[test]
    fn a_restricted_policy_infers_the_manager_port_and_never_emits_an_empty_port_rule() {
        let files = sample_chart_files();
        let egress_ports = |url: &str, extra: &str| -> Vec<Vec<u64>> {
            let values = format!(
                "management:\n  token: test-credential\n  url: {url}\nruntime:\n  networkPolicy:\n    enabled: true\n    mode: restricted\n{extra}"
            );
            let rendered = crate::test_utils::helm_template(&files, Some(&values));
            rendered.assert_ok("restricted policy");
            let policy = serde_yaml::Deserializer::from_str(&rendered.stdout)
                .map(|d| serde_yaml::Value::deserialize(d).unwrap())
                .find(|d| d["kind"] == "NetworkPolicy")
                .unwrap();
            policy["spec"]["egress"]
                .as_sequence()
                .unwrap()
                .iter()
                .map(|rule| {
                    assert!(
                        !rule.as_mapping().unwrap().is_empty(),
                        "an empty rule allows everything"
                    );
                    rule["ports"]
                        .as_sequence()
                        .map(|p| p.iter().map(|x| x["port"].as_u64().unwrap()).collect())
                        .unwrap_or_default()
                })
                .collect()
        };
        // An http URL without a port needs port 80.
        let http = egress_ports("http://manager.example.test", "");
        assert!(http.iter().flatten().any(|p| *p == 80), "{http:?}");
        // Clearing the port list with an https URL still reaches the manager on 443.
        let https = egress_ports(
            "https://manager.example.test",
            "    egress:\n      ports: []\n",
        );
        assert!(https.iter().flatten().any(|p| *p == 443), "{https:?}");
        // An explicit port is used as written, and no rule has an empty ports list.
        let explicit = egress_ports(
            "https://manager.example.test:9443",
            "    egress:\n      ports: []\n",
        );
        assert_eq!(explicit.last().unwrap(), &vec![9443]);
    }

    #[test]
    fn a_restricted_aws_policy_allows_the_pod_identity_agent_and_nothing_else_open() {
        let files = sample_chart_files();
        let policy = |platform: &str| {
            let values = format!(
                "management:\n  token: test-credential\n  url: https://manager.example.test\nbasePlatform: {platform}\nruntime:\n  networkPolicy:\n    enabled: true\n    mode: restricted\n"
            );
            let rendered = crate::test_utils::helm_template(&files, Some(&values));
            rendered.assert_ok("restricted aws policy");
            let found = serde_yaml::Deserializer::from_str(&rendered.stdout)
                .map(|d| serde_yaml::Value::deserialize(d).unwrap())
                .find(|d| d["kind"] == "NetworkPolicy")
                .unwrap();
            found
        };
        let aws = policy("aws");
        let rules = aws["spec"]["egress"].as_sequence().unwrap();
        for rule in rules {
            assert!(!rule.as_mapping().unwrap().is_empty());
        }
        let agent = rules
            .iter()
            .find(|r| r["to"][0]["ipBlock"]["cidr"] == "169.254.170.23/32")
            .expect("pod identity rule");
        assert_eq!(agent["to"][1]["ipBlock"]["cidr"], "fd00:ec2::23/128");
        assert_eq!(agent["ports"][0]["port"], 80);
        // Other platforms get no Pod Identity rule.
        let gcp = serde_yaml::to_string(&policy("gcp")).unwrap();
        assert!(!gcp.contains("169.254.170.23"));
    }

    #[test]
    fn runtime_cleanup_uses_a_pinned_scope_and_nonblocking_deletes() {
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &sample_stack(),
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "sample-stack".to_string(),
            },
        )
        .expect("chart");

        let scope = &chart.files["templates/runtime-cleanup-scope.yaml"];
        assert!(scope.contains("immutable: true"));
        assert!(scope.contains("resourceLabelKey"));
        assert!(scope.contains("Runtime cleanup scope is pinned"));

        assert!(!chart.files.contains_key("templates/cleanup-rbac.yaml"));
        let rbac = &chart.files["templates/role.yaml"];
        assert!(rbac.contains(
            "resources: [\"configmaps\", \"secrets\", \"services\", \"pods\", \"persistentvolumeclaims\"]"
        ));
        assert!(rbac.contains("resources: [\"pods/log\"]\n    verbs: [\"get\"]"));
        assert!(rbac.contains("resources: [\"jobs\"]"));
        assert!(rbac.contains("apiGroups: [\"networking.gke.io\"]"));
        assert!(rbac.contains("apiGroups: [\"alb.networking.azure.io\"]"));

        let cleanup = &chart.files["templates/cleanup-job.yaml"];
        assert!(cleanup.contains("scope_contract="));
        assert!(
            cleanup.contains("read -r legacy_deployment_label_key"),
            "BusyBox ash collapses empty IFS fields, so parse the optional legacy key as its own line"
        );
        assert!(cleanup.contains("scope_data_count\" != 6"));
        assert!(cleanup.contains("ambiguous legacy ownership"));
        assert!(cleanup.contains("jobs.batch,pods"));
        assert!(cleanup.contains("pending-deletions"));
        for line in cleanup
            .lines()
            .filter(|line| line.contains("kubectl ") && line.contains(" delete "))
        {
            assert!(
                line.contains("--wait=false"),
                "cleanup deletion must not require watch permission: {line}"
            );
        }

        let values = format!(
            "{}\nruntime:\n  cleanup:\n    onUninstall:\n      deletePersistentVolumeClaims: true\n",
            chart.files["examples/onprem.yaml"]
        );
        let validated = crate::test_utils::helm_template_and_validate(&chart.files, Some(&values));
        validated.assert_ok("PVC-enabled cleanup template");
        let rendered = crate::test_utils::helm_template(&chart.files, Some(&values));
        rendered.assert_ok("PVC-enabled cleanup manifest extraction");
        let docs = parse_manifest_docs(&rendered.stdout);
        let cleanup_job = docs_by_kind(&docs, "Job")
            .into_iter()
            .find(|job| {
                job.get("metadata")
                    .and_then(|metadata| metadata.get("name"))
                    .and_then(YamlValue::as_str)
                    .is_some_and(|name| name.ends_with("-cleanup"))
            })
            .expect("rendered cleanup Job");
        let script = cleanup_job
            .get("spec")
            .and_then(|spec| spec.get("template"))
            .and_then(|template| template.get("spec"))
            .and_then(|spec| spec.get("containers"))
            .and_then(YamlValue::as_sequence)
            .and_then(|containers| containers.first())
            .and_then(|container| container.get("command"))
            .and_then(YamlValue::as_sequence)
            .and_then(|command| command.get(2))
            .and_then(YamlValue::as_str)
            .expect("cleanup shell script");
        assert!(script.contains("resource_label_go_template="));
        assert!(script.contains("-o \"go-template=$resource_label_go_template\""));
        let mut child = std::process::Command::new("sh")
            .arg("-n")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("start shell syntax check");
        use std::io::Write as _;
        child
            .stdin
            .take()
            .expect("shell stdin")
            .write_all(script.as_bytes())
            .expect("write cleanup script");
        assert!(
            child.wait().expect("shell syntax result").success(),
            "cleanup Job must contain valid POSIX shell"
        );
    }

    #[test]
    fn generated_product_chart_embeds_a_distinct_remote_operator() {
        let chart = sample_product_chart();
        let branded_chart =
            sample_product_chart_with_collector_and_label_domain(false, Some("acme.dev"));
        let default_domain_chart =
            sample_product_chart_with_collector_and_label_domain(false, Some("alien.dev"));
        let display_name_chart =
            sample_product_chart_with_collector_and_label_domain(false, Some("My Cool App"));

        assert!(!chart.files.contains_key("crds/alien-access-requests.yaml"));
        assert!(
            branded_chart.files["values.yaml"].contains("deploymentLabelKey: 'acme/deployment'")
        );
        assert!(
            default_domain_chart.files["values.yaml"]
                .contains("deploymentLabelKey: 'alien.dev/deployment'"),
            "the explicit default domain must keep the runtime's qualified current label"
        );
        assert!(
            default_domain_chart.files["values.yaml"].contains("legacyDeploymentLabelKey: \"\""),
            "the explicit default domain has no distinct legacy key"
        );
        assert!(
            display_name_chart.files["values.yaml"]
                .contains("deploymentLabelKey: 'mycoolapp/deployment'"),
            "free-form brands must use the runtime's DNS-safe current label"
        );
        assert!(
            display_name_chart.files["values.yaml"].contains("legacyDeploymentLabelKey: \"\""),
            "an invalid legacy domain must not become a Kubernetes label key"
        );
        let crd_template = &chart.files["templates/remote-operator-crd.yaml"];
        assert!(crd_template.contains("if .Values.remoteOperator.enabled"));
        assert!(crd_template.contains("helm.sh/resource-policy: keep"));
        assert!(crd_template.contains("if not $existing"));
        assert!(chart.files["README.md"]
            .contains("disabled by default and adds no cluster-scoped resources until enabled"));
        assert!(chart.files["README.md"].contains("retains that CRD on rollback and uninstall"));
        assert!(chart.files["README.md"].contains("deleting its exact retained identity records"));
        let remote_template = &chart.files["templates/remote-operator.yaml"];
        assert!(chart.files["Chart.yaml"].contains("alien.dev/remote-operator-lifecycle: \"v2\""));
        assert!(remote_template.contains(".Values.remoteOperator.enabled"));
        assert!(remote_template.contains("deployment.remoteOperatorResourceName"));
        assert!(!remote_template.contains("setup-owned"));
        assert!(!remote_template.contains("kind: 'Secret'"));
        let checks = &chart.files["templates/remote-operator-checks.yaml"];
        assert!(checks.contains("Refusing adoption"));
        assert!(checks.contains("managedResourceExists"));
        assert!(checks.contains("predates the Remote Operator rollback guard"));
        assert!(
            checks.contains("predates the Remote Operator rollback guard introduced at revision")
        );
        assert!(checks.contains("perform a disabled bridge upgrade with --history-max 1"));
        assert!(checks.contains("Helm SQL storage backend is unsupported"));
        assert!(chart.files["values.yaml"].contains("helmHistoryBackend: secret"));
        assert!(checks.contains("eq .Values.remoteOperator.helmHistoryBackend \"secret\""));
        assert!(checks.contains("lookup \"v1\" \"Secret\" .Release.Namespace \"\""));
        assert!(!checks.contains("$historyStores := list"));
        let lifecycle_capability =
            &chart.files["templates/remote-operator-lifecycle-capability.yaml"];
        assert!(lifecycle_capability.contains("remote-operator-lifecycle-capability: \"v2\""));
        assert!(!lifecycle_capability.contains("helm.sh/resource-policy: keep"));
        assert!(lifecycle_capability.contains("immutable: true"));
        assert!(lifecycle_capability.contains("$firstGuardRevision := .Release.Revision"));
        assert!(lifecycle_capability.contains("$lifecycleCapability.data"));
        assert!(
            lifecycle_capability.contains("firstGuardRevision: {{ $firstGuardRevision | quote }}")
        );
        let cleanup_rbac = &chart.files["templates/remote-operator-cleanup-rbac.yaml"];
        assert!(!cleanup_rbac.contains("if .Values.remoteOperator.enabled"));
        assert!(!cleanup_rbac.contains("helm.sh/hook"));
        assert!(!cleanup_rbac.contains("before-hook-creation"));
        assert!(cleanup_rbac.contains("meta.helm.sh/release-name"));
        assert!(cleanup_rbac.contains("meta.helm.sh/release-namespace"));
        assert!(cleanup_rbac.contains("resources: [\"persistentvolumeclaims\"]"));
        assert!(cleanup_rbac.contains("resources: [\"deployments\"]"));
        assert!(!cleanup_rbac.contains("resources: [\"serviceaccounts\"]"));
        assert!(!cleanup_rbac.contains("resources: [\"roles\"]"));
        assert!(!cleanup_rbac.contains("resources: [\"rolebindings\"]"));
        assert!(!cleanup_rbac.contains("remoteOperatorLifecycleCheckName"));
        assert!(!cleanup_rbac.contains("helm.sh/resource-policy: keep"));
        let cleanup = &chart.files["templates/remote-operator-cleanup-job.yaml"];
        assert!(cleanup.contains("helm.sh/hook\": pre-delete"));
        assert!(cleanup.contains(
            "serviceAccountName: {{ include \"deployment.remoteOperatorCleanupName\" . }}"
        ));
        assert!(cleanup.contains("$identityRecord := lookup \"v1\" \"ConfigMap\""));
        assert!(cleanup.contains("$lifecycleCapability := lookup \"v1\" \"ConfigMap\""));
        assert!(cleanup.contains("if or (not .Values.remoteOperator.enabled) $lifecycleCapability"));
        assert!(!cleanup.contains("delete_lifecycle_check_rbac"));
        assert!(!cleanup.contains("delete_cleanup_rbac"));
        assert!(!cleanup.contains("lifecycle_check_name"));
        assert!(
            cleanup.contains("owned_by_this_release"),
            "same-name foreign identity storage must not block uninstall"
        );
        assert!(cleanup.contains("--ignore-not-found -o name"));
        assert!(cleanup.contains("cannot determine whether $1 $namespace/$2 exists"));
        assert!(cleanup.contains(
            "completion record $namespace/$identity_completion exists without its identity record"
        ));
        assert!(cleanup.contains("require_field deployment"));
        assert!(cleanup.contains("require_field persistentvolumeclaim"));
        assert!(cleanup.contains("identity_initialized"));
        assert!(cleanup.contains("initialized record"));
        assert!(cleanup.contains("identity_initialized_phase"));
        assert!(cleanup.contains("unknown identity phase"));
        assert!(!cleanup.contains("operator_has_started"));
        assert!(!cleanup.contains("startedAt"));
        assert!(!cleanup.contains("Retaining the prepared Remote Operator identity"));
        assert!(!cleanup.contains("claimName:"));
        assert!(cleanup.contains(
            "delete deployment \"$resource_name\" --ignore-not-found=true --cascade=foreground --wait=false"
        ));
        assert!(cleanup.contains(
            "if resource_exists configmap \"$identity_completion\"; then\n                require_field configmap \"$identity_completion\""
        ));
        for assignment in [
            "resource_name={{ include \"deployment.remoteOperatorResourceName\" . | quote }}",
            "identity_record={{ $identityRecordName | quote }}",
            "identity_initialized={{ $identityInitializedName | quote }}",
            "identity_completion={{ $identityCompletionName | quote }}",
            "identity_pvc={{ printf \"%s-identity\" $identityRecordName | quote }}",
            "lifecycle_capability={{ $lifecycleCapabilityName | quote }}",
            "remote_operator_enabled={{ .Values.remoteOperator.enabled | quote }}",
        ] {
            assert!(
                cleanup.contains(assignment),
                "cleanup script must initialize {assignment}"
            );
        }
        assert!(cleanup.contains(
            "delete persistentvolumeclaim \"$identity_pvc\" --ignore-not-found=true --wait=false"
        ));
        assert!(cleanup.contains(
            "while resource_exists deployment \"$resource_name\" || resource_exists persistentvolumeclaim \"$identity_pvc\"; do"
        ));
        assert!(cleanup.contains("durable_delete_seconds_remaining=75"));
        assert!(!cleanup.contains("cleanup_name"));
        assert!(!cleanup.contains("delete serviceaccount"));
        assert!(!cleanup.contains("delete role \"$cleanup"));
        assert!(!cleanup.contains("delete rolebinding"));
        let pvc_delete = cleanup
            .rfind("delete persistentvolumeclaim \"$identity_pvc\"")
            .expect("identity PVC deletion");
        let completion_delete = cleanup
            .rfind("delete configmap \"$identity_completion\"")
            .expect("completion deletion");
        let initialized_delete = cleanup
            .rfind("delete configmap \"$identity_initialized\"")
            .expect("initialization deletion");
        let capability_delete = cleanup
            .rfind("delete configmap \"$lifecycle_capability\"")
            .expect("capability deletion");
        let record_delete = cleanup
            .rfind("delete configmap \"$identity_record\"")
            .expect("identity record deletion");
        assert!(pvc_delete < completion_delete);
        assert!(completion_delete < initialized_delete);
        assert!(initialized_delete < capability_delete);
        assert!(capability_delete < record_delete);
        let rollback_guard = &chart.files["templates/remote-operator-rollback-guard.yaml"];
        assert!(rollback_guard.contains("helm.sh/hook\": pre-rollback"));
        assert!(rollback_guard.contains("--ignore-not-found=true --output=name"));
        assert!(rollback_guard.contains("if [ -n \"$identity_completion_resource\" ]"));
        assert!(checks.contains("missing from a partial installation"));
        assert!(checks.contains("remoteOperator.bootstrapIdentity has already been consumed"));
        assert!(checks.contains("(not .Values.remoteOperator.bootstrapIdentity)"));
        assert!(checks.contains("$encryptionKey | sha256sum"));
        assert!(checks.contains("pins credentials Secret"));
        assert!(checks.contains("pins encryption-key SHA-256"));
        assert!(checks.contains("completed Remote Operator identity"));
        assert!(checks.contains("exact prepared identity retry"));
        assert!(checks.contains("prepared Remote Operator retry may reuse only"));
        assert!(checks.contains("managed resources exist without the retained identity record"));
        assert!(checks.contains("if or .Release.IsInstall .Release.IsUpgrade"));
        assert!(checks.contains("Retained Remote Operator lifecycle records already exist"));
        assert!(checks.contains("Remote Operator cleanup authority is absent or does not match"));
        assert!(checks.contains("Perform one successful disabled bridge upgrade"));
        assert!(checks.contains("$expectedCleanupRoleRules := list"));
        assert!(checks.contains("$cleanupRoleBinding := lookup"));
        assert!(remote_template.contains("helm.sh/resource-policy: keep"));
        let identity_record = &chart.files["templates/remote-operator-identity-record.yaml"];
        assert!(identity_record.contains("alien.dev/remote-operator-identity-record"));
        assert!(identity_record.contains("deployment.remoteOperatorIdentityRecordName"));
        assert!(identity_record.contains("helm.sh/hook: pre-install,pre-upgrade"));
        assert!(identity_record.contains("helm.sh/resource-policy: keep"));
        assert!(identity_record.contains("immutable: true"));
        assert!(identity_record.contains("credentialsSecretName"));
        assert!(identity_record.contains("encryptionKeySha256"));
        let identity_initialized =
            &chart.files["templates/remote-operator-identity-initialized.yaml"];
        assert!(identity_initialized.contains("remoteOperatorIdentityInitializedName"));
        assert!(identity_initialized.contains("alien.dev/remote-operator-identity-phase: pending"));
        assert!(identity_initialized.contains("helm.sh/resource-policy: keep"));
        assert!(identity_initialized.contains("immutable: false"));
        let identity_initialized_rbac =
            &chart.files["templates/remote-operator-identity-initialized-rbac.yaml"];
        assert!(identity_initialized_rbac.contains("resources: [\"configmaps\"]"));
        assert!(identity_initialized_rbac.contains("verbs: [\"get\", \"patch\", \"update\"]"));
        assert!(identity_initialized_rbac.contains(
            "resourceNames:\n      - {{ include \"deployment.remoteOperatorIdentityInitializedName\" . }}"
        ));
        assert!(!chart
            .files
            .contains_key("templates/remote-operator-lifecycle-check-rbac.yaml"));
        let manager_role = &chart.files["templates/role.yaml"];
        assert!(!manager_role.contains("deployment.remoteOperatorLifecycleCheckName"));
        assert!(!manager_role.contains("deployment.remoteOperatorCleanupName"));
        let history_backend_check =
            &chart.files["templates/remote-operator-history-backend-check.yaml"];
        assert!(history_backend_check.contains("helm.sh/hook\": pre-upgrade"));
        assert!(history_backend_check.contains("helm.sh/hook-weight\": \"-127\""));
        assert!(history_backend_check.contains("hook-succeeded,hook-failed"));
        assert!(history_backend_check.contains("sh.helm.release.v1.%s.v%d"));
        assert!(!history_backend_check.contains("kind: Role"));
        assert!(!history_backend_check.contains("kind: ServiceAccount"));
        assert!(history_backend_check.contains("automountServiceAccountToken: false"));
        assert!(history_backend_check.contains("secretName: {{ $historyRecordName | quote }}"));
        assert!(history_backend_check.contains("name: {{ $historyRecordName | quote }}"));
        assert!(history_backend_check.contains("history_proof={{ randAlphaNum 32 | quote }}"));
        assert!(history_backend_check.contains("base64 -d /history/release | gzip -d"));
        assert!(history_backend_check.contains("this exact pending upgrade"));
        let identity_completion = &chart.files["templates/remote-operator-identity-complete.yaml"];
        assert!(identity_completion.contains("helm.sh/hook: post-install,post-upgrade"));
        assert!(identity_completion.contains("alien.dev/remote-operator-identity-phase: complete"));
        assert!(!identity_completion.contains("alien.dev/remote-operator-identity-record"));
        let identity_gate = &chart.files["templates/remote-operator-identity-gate.yaml"];
        assert!(identity_gate.contains("helm.sh/hook-weight\": \"90"));
        assert!(identity_gate.contains("deployment_ready=false"));
        assert!(identity_gate.contains("Remote Operator became ready without recording"));
        assert!(identity_gate.contains("deployment.remoteOperatorResourceName"));
        assert!(identity_gate.contains(
            "serviceAccountName: {{ include \"deployment.managerServiceAccountName\" . }}"
        ));
        assert!(remote_template.contains("name: 'OPERATOR_READINESS_PORT'"));
        assert!(remote_template.contains("name: 'OPERATOR_IDENTITY_INITIALIZED_CONFIGMAP'"));
        assert!(remote_template.contains("path: /ready"));
        assert!(remote_template.contains("port: readiness"));
        for (name, template) in [
            ("identity record", identity_record),
            ("identity initialization", identity_initialized),
            ("identity completion", identity_completion),
        ] {
            let enabled_gate = template
                .find("if .Values.remoteOperator.enabled")
                .unwrap_or_else(|| panic!("{name} must gate live lookups on enablement"));
            let first_lookup = template
                .find("lookup \"")
                .unwrap_or_else(|| panic!("{name} must contain a live lookup"));
            assert!(
                enabled_gate < first_lookup,
                "{name} must not perform a live lookup before checking enablement"
            );
        }
        let lifecycle_gate = checks
            .find("if or .Release.IsInstall .Release.IsUpgrade")
            .expect("lifecycle checks must run on every install and upgrade");
        let first_lifecycle_lookup = checks
            .find("lookup \"v1\" \"ConfigMap\"")
            .expect("lifecycle checks must perform exact ConfigMap lookups");
        assert!(lifecycle_gate < first_lifecycle_lookup);
        let cleanup_authority_gate = checks
            .find("if and .Release.IsUpgrade .Values.remoteOperator.enabled")
            .expect("enabled upgrades must verify their disabled-baseline cleanup authority");
        let cleanup_authority_lookup = checks
            .find("$cleanupServiceAccount := lookup")
            .expect("enabled upgrades must look up the cleanup ServiceAccount");
        let identity_retention_lookup = checks
            .find("$identityRecord := lookup \"v1\" \"ConfigMap\"")
            .expect("identity checks must look up the retained identity record");
        assert!(cleanup_authority_gate < cleanup_authority_lookup);
        assert!(cleanup_authority_lookup < identity_retention_lookup);
        assert!(chart.files["values.yaml"].contains("bootstrapIdentity: false"));
        let schema: serde_json::Value =
            serde_json::from_str(&chart.files["values.schema.json"]).unwrap();
        assert_eq!(
            schema["properties"]["remoteOperator"]["additionalProperties"],
            false
        );
        assert_eq!(
            schema["properties"]["remoteOperator"]["properties"]["bootstrapIdentity"]["type"],
            "boolean"
        );
        assert_eq!(
            schema["properties"]["remoteOperator"]["properties"]["existingSecret"]["properties"]
                ["encryptionKeySha256"]["maxLength"],
            64
        );
        assert_eq!(
            schema["properties"]["remoteOperator"]["properties"]["podLabels"]["propertyNames"]
                ["not"]["enum"],
            serde_json::json!([
                "app.kubernetes.io/name",
                "app.kubernetes.io/instance",
                "alien.dev/log-collector-exclude"
            ])
        );

        let reserved_pod_label = crate::test_utils::helm_template(
            &chart.files,
            Some(
                r#"
remoteOperator:
  podLabels:
    app.kubernetes.io/name: overridden
"#,
            ),
        );
        assert!(matches!(
            reserved_pod_label.status,
            crate::test_utils::LinterStatus::Failed(_)
        ));
        assert!(
            reserved_pod_label.stderr.contains("app.kubernetes.io/name"),
            "Helm must identify the reserved pod label: {}",
            reserved_pod_label.stderr
        );

        crate::test_utils::helm_lint(&chart.files)
            .assert_ok("product chart with disabled Remote Operator");
        let disabled = crate::test_utils::helm_template(&chart.files, None);
        disabled.assert_ok("product chart with disabled Remote Operator");
        assert!(
            !disabled.stdout.contains("kind: CustomResourceDefinition"),
            "a namespace-only product install must not submit the cluster-scoped CRD"
        );
        let disabled_documents = parse_manifest_docs(&disabled.stdout);
        let cleanup_service_account = docs_by_kind(&disabled_documents, "ServiceAccount")
            .into_iter()
            .find(|document| {
                yaml_path(document, &["metadata", "name"])
                    .and_then(YamlValue::as_str)
                    .is_some_and(|name| name.contains("-cleanup-"))
            })
            .expect("disabled baseline cleanup ServiceAccount");
        let cleanup_name = yaml_path(&cleanup_service_account, &["metadata", "name"])
            .and_then(YamlValue::as_str)
            .expect("cleanup ServiceAccount name");
        assert!(yaml_path(
            &cleanup_service_account,
            &["metadata", "annotations", "helm.sh/hook"]
        )
        .is_none());
        let cleanup_role = docs_by_kind(&disabled_documents, "Role")
            .into_iter()
            .find(|document| {
                yaml_path(document, &["metadata", "name"]).and_then(YamlValue::as_str)
                    == Some(cleanup_name)
            })
            .expect("disabled baseline cleanup Role");
        let cleanup_rules = yaml_path(&cleanup_role, &["rules"])
            .and_then(YamlValue::as_sequence)
            .expect("cleanup Role rules");
        assert_eq!(cleanup_rules.len(), 3);
        assert!(cleanup_rules.iter().all(|rule| {
            yaml_path(rule, &["resources"])
                .and_then(YamlValue::as_sequence)
                .into_iter()
                .flatten()
                .filter_map(YamlValue::as_str)
                .all(|resource| !matches!(resource, "serviceaccounts" | "roles" | "rolebindings"))
        }));
        let cleanup_role_binding = docs_by_kind(&disabled_documents, "RoleBinding")
            .into_iter()
            .find(|document| {
                yaml_path(document, &["metadata", "name"]).and_then(YamlValue::as_str)
                    == Some(cleanup_name)
            })
            .expect("disabled baseline cleanup RoleBinding");
        let cleanup_subject_name = yaml_path(&cleanup_role_binding, &["subjects"])
            .and_then(YamlValue::as_sequence)
            .and_then(|subjects| subjects.first())
            .and_then(|subject| yaml_path(subject, &["name"]))
            .and_then(YamlValue::as_str);
        assert_eq!(cleanup_subject_name, Some(cleanup_name));
        assert_eq!(
            yaml_path(&cleanup_role_binding, &["roleRef", "name"]).and_then(YamlValue::as_str),
            Some(cleanup_name)
        );
        let cleanup_job = docs_by_kind(&disabled_documents, "Job")
            .into_iter()
            .find(|document| {
                yaml_path(document, &["metadata", "name"]).and_then(YamlValue::as_str)
                    == Some(cleanup_name)
            })
            .expect("disabled baseline cleanup Job");
        assert_eq!(
            yaml_path(&cleanup_job, &["metadata", "annotations", "helm.sh/hook"])
                .and_then(YamlValue::as_str),
            Some("pre-delete")
        );

        // Client-only rendering cannot satisfy the live Secret and ownership
        // lookups. The Kind lifecycle test exercises this unmodified chart
        // against the Kubernetes API.
        let mut render_files = chart.files.clone();
        render_files.shift_remove("templates/remote-operator-checks.yaml");
        let rendered = crate::test_utils::helm_template(
            &render_files,
            Some(
                r#"
management:
  url: https://manager.example.com
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#,
            ),
        );
        rendered.assert_ok("enabled Remote Operator product chart");
        assert!(rendered.stdout.contains("secretName: 'setup-owned'"));
        assert!(rendered.stdout.contains(
            "registry.example.com/operator@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(rendered
            .stdout
            .contains("value: 'https://manager.example.com'"));
        let documents = parse_manifest_docs(&rendered.stdout);
        assert!(documents.iter().any(|document| {
            yaml_str(document, "kind") == Some("CustomResourceDefinition")
                && yaml_path(document, &["metadata", "name"]).and_then(YamlValue::as_str)
                    == Some("alienaccessrequests.accessrequests.alien")
        }));
        let identity_record = documents
            .iter()
            .find(|document| {
                yaml_str(document, "kind") == Some("ConfigMap")
                    && yaml_path(
                        document,
                        &[
                            "metadata",
                            "labels",
                            "alien.dev/remote-operator-identity-record",
                        ],
                    )
                    .and_then(YamlValue::as_str)
                        == Some("true")
            })
            .expect("retained Remote Operator identity record");
        assert_eq!(
            yaml_path(identity_record, &["immutable"]).and_then(YamlValue::as_bool),
            Some(true)
        );
        assert_eq!(
            yaml_path(identity_record, &["data", "credentialsSecretName"])
                .and_then(YamlValue::as_str),
            Some("setup-owned")
        );
        assert_eq!(
            yaml_path(identity_record, &["data", "encryptionKeySha256"])
                .and_then(YamlValue::as_str),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        let identity_completion = documents
            .iter()
            .find(|document| {
                yaml_str(document, "kind") == Some("ConfigMap")
                    && yaml_path(
                        document,
                        &[
                            "metadata",
                            "labels",
                            "alien.dev/remote-operator-identity-phase",
                        ],
                    )
                    .and_then(YamlValue::as_str)
                        == Some("complete")
            })
            .expect("retained Remote Operator completion record");
        assert_eq!(
            yaml_path(identity_completion, &["data", "identityRecordName"])
                .and_then(YamlValue::as_str),
            Some("test-release-remote-operator-ab7b1d5677627240")
        );
        assert!(
            yaml_path(
                identity_completion,
                &[
                    "metadata",
                    "labels",
                    "alien.dev/remote-operator-identity-record"
                ]
            )
            .is_none(),
            "the UI marker selector belongs only on the prepared identity pin"
        );
        let remote_deployment = documents
            .iter()
            .find(|document| {
                yaml_str(document, "kind") == Some("Deployment")
                    && yaml_path(document, &["metadata", "name"]).and_then(YamlValue::as_str)
                        == Some("test-release-remote-operator-ab7b1d5677627240")
            })
            .expect("release-specific Remote Operator Deployment");
        assert_eq!(
            yaml_path(
                remote_deployment,
                &["metadata", "labels", "app.kubernetes.io/managed-by"]
            )
            .and_then(YamlValue::as_str),
            Some("Helm")
        );
        assert_eq!(
            yaml_path(
                remote_deployment,
                &[
                    "spec",
                    "template",
                    "metadata",
                    "labels",
                    "app.kubernetes.io/instance"
                ]
            )
            .and_then(YamlValue::as_str),
            Some("test-release-remote-operator-ab7b1d5677627240")
        );
        assert!(documents.iter().any(|document| {
            yaml_str(document, "kind") == Some("ServiceAccount")
                && yaml_path(document, &["metadata", "name"]).and_then(YamlValue::as_str)
                    == Some("test-release-remote-operator-ab7b1d5677627240")
        }));
    }

    #[test]
    fn product_pod_logs_follow_branded_runtime_scope() {
        let mut files =
            sample_product_chart_with_collector_and_label_domain(true, Some("acme.dev")).files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let values = r#"
management:
  url: https://manager.example.com
logCollector:
  enabled: true
  mode: podApi
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#;
        let rendered =
            crate::test_utils::helm_template_for_release(&files, Some(values), "customer-one");
        rendered.assert_ok("branded product Pod logs");
        let docs = parse_manifest_docs(&rendered.stdout);
        let remote = docs_by_kind(&docs, "Deployment")
            .into_iter()
            .find(|deployment| {
                operator_env_value(&deployment, "OPERATOR_POD_LOG_LABEL_KEY").is_some()
            })
            .expect("Remote Operator Deployment");
        assert_eq!(
            operator_env_value(&remote, "OPERATOR_POD_LOG_LABEL_KEY"),
            Some("acme/deployment")
        );
        assert_eq!(
            operator_env_value(&remote, "OPERATOR_POD_LOG_LABEL_VALUE"),
            Some("customer-one")
        );
        assert_eq!(
            operator_env_value(&remote, "ALIEN_RUNTIME_DEPLOYMENT_LABEL_KEY"),
            Some("acme/deployment")
        );
        assert_eq!(
            operator_env_value(&remote, "ALIEN_RUNTIME_DEPLOYMENT_LABEL_VALUE"),
            Some("customer-one")
        );
        assert!(docs_by_kind(&docs, "DaemonSet").is_empty());
        assert!(!rendered.stdout.contains("hostPath:"));
    }

    #[test]
    fn product_chart_omits_cleanup_job_on_first_enabled_render_without_baseline_lifecycle_capability(
    ) {
        let mut files = sample_product_chart().files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let rendered = crate::test_utils::helm_template(
            &files,
            Some(
                r#"
management:
  url: https://manager.example.com
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#,
            ),
        );
        rendered.assert_ok("product chart without retained Remote Operator identity");
        let documents = parse_manifest_docs(&rendered.stdout);
        let cleanup_service_account = docs_by_kind(&documents, "ServiceAccount")
            .into_iter()
            .find(|document| {
                yaml_path(document, &["metadata", "name"])
                    .and_then(YamlValue::as_str)
                    .is_some_and(|name| name.contains("-cleanup-"))
            })
            .expect("ordinary cleanup ServiceAccount");
        let cleanup_name = yaml_path(&cleanup_service_account, &["metadata", "name"])
            .and_then(YamlValue::as_str)
            .expect("cleanup ServiceAccount name");
        assert!(yaml_path(
            &cleanup_service_account,
            &["metadata", "annotations", "helm.sh/hook"]
        )
        .is_none());
        assert!(
            !docs_by_kind(&documents, "Job").iter().any(|document| {
                yaml_path(document, &["metadata", "name"]).and_then(YamlValue::as_str)
                    == Some(cleanup_name)
            }),
            "the first enabled render must wait for the disabled baseline lifecycle capability before rendering the cleanup Job"
        );
        assert!(documents.iter().any(|document| {
            yaml_str(document, "kind") == Some("ConfigMap")
                && yaml_path(
                    document,
                    &[
                        "metadata",
                        "labels",
                        "alien.dev/remote-operator-identity-record",
                    ],
                )
                .and_then(YamlValue::as_str)
                    == Some("true")
        }));
    }

    #[test]
    fn product_chart_fullname_override_cannot_hide_completed_remote_identity() {
        let chart = sample_product_chart();
        let identity_record = &chart.files["templates/remote-operator-identity-record.yaml"];
        let checks = &chart.files["templates/remote-operator-checks.yaml"];

        assert!(identity_record.contains(".Release.Namespace .Release.Name | sha256sum"));
        assert!(identity_record.contains("deployment.remoteOperatorReleaseIdentity"));
        assert!(checks.contains("$identityCompletion := lookup"));
        assert!(checks.contains("identity volume is missing from a partial installation"));

        let render = |fullname_override: &str| {
            let mut files = chart.files.clone();
            files.shift_remove("templates/remote-operator-checks.yaml");
            let values = format!(
                r#"
fullnameOverride: {fullname_override}
management:
  url: https://manager.example.com
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#
            );
            let rendered = crate::test_utils::helm_template(&files, Some(&values));
            rendered.assert_ok("Remote Operator name ignores product fullnameOverride");
            rendered.stdout
        };

        let before = render("first-product-name");
        let after = render("replacement-product-name");
        let stable_name = "test-release-remote-operator-ab7b1d5677627240";
        for manifest in [&before, &after] {
            assert!(manifest.contains(&format!("name: {stable_name}")));
            assert!(manifest.contains(&format!("identityRecordName: \"{stable_name}\"")));
            assert!(manifest.contains(&format!("name: {stable_name}-complete")));
            let documents = parse_manifest_docs(manifest);
            let deployments = docs_by_kind(&documents, "Deployment");
            let remote = deployments
                .iter()
                .find(|deployment| {
                    yaml_path(deployment, &["metadata", "name"]).and_then(YamlValue::as_str)
                        == Some(stable_name)
                })
                .expect("stable Remote Operator Deployment");
            let runtime = deployments
                .iter()
                .find(|deployment| {
                    yaml_path(deployment, &["metadata", "name"]).and_then(YamlValue::as_str)
                        != Some(stable_name)
                })
                .expect("runtime Deployment");
            for suffix in ["KEY", "VALUE"] {
                let env_name = format!("ALIEN_RUNTIME_DEPLOYMENT_LABEL_{suffix}");
                assert_eq!(
                    operator_env_value(remote, &env_name),
                    operator_env_value(runtime, &env_name),
                    "Remote Operator and runtime must share the rendered label scope"
                );
            }
        }
    }

    #[test]
    fn product_chart_normalizes_a_dotted_release_name_for_remote_operator_resources() {
        let mut files = sample_product_chart().files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let values = r#"
management:
  url: https://manager.example.com
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#;

        crate::test_utils::helm_template_and_validate_for_release(
            &files,
            Some(values),
            "leading.middle.trailing",
        )
        .assert_ok("product Remote Operator with a dotted Helm release name");

        let rendered = crate::test_utils::helm_template_for_release(
            &files,
            Some(values),
            "leading.middle.trailing",
        );
        rendered.assert_ok("render product Remote Operator with a dotted Helm release name");
        assert!(rendered
            .stdout
            .contains("name: leading-middle-traili-remote-operator-"));
        assert!(!rendered
            .stdout
            .contains("name: leading.middle.trailing-remote-operator-"));
    }

    #[test]
    fn product_chart_reserves_the_cleanup_suffix_for_long_release_names() {
        let mut files = sample_product_chart().files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let values = r#"
management:
  url: https://manager.example.com
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#;
        let release_name = "a".repeat(53);
        let rendered =
            crate::test_utils::helm_template_for_release(&files, Some(values), &release_name);
        rendered.assert_ok("product Remote Operator with a maximum-length Helm release name");

        let documents = parse_manifest_docs(&rendered.stdout);
        let service_accounts = docs_by_kind(&documents, "ServiceAccount");
        let operator_name = service_accounts
            .iter()
            .find(|document| {
                yaml_path(document, &["metadata", "annotations", "helm.sh/hook"]).is_none()
                    && yaml_path(document, &["metadata", "name"])
                        .and_then(YamlValue::as_str)
                        .is_some_and(|name| name.contains("-remote-operator-"))
            })
            .and_then(|document| {
                yaml_path(document, &["metadata", "name"]).and_then(YamlValue::as_str)
            })
            .expect("Remote Operator ServiceAccount");
        let cleanup_name = service_accounts
            .iter()
            .find(|document| {
                yaml_path(document, &["metadata", "name"])
                    .and_then(YamlValue::as_str)
                    .is_some_and(|name| name.contains("-cleanup-"))
            })
            .and_then(|document| {
                yaml_path(document, &["metadata", "name"]).and_then(YamlValue::as_str)
            })
            .expect("ordinary Remote Operator cleanup ServiceAccount");

        assert_eq!(operator_name.len(), 54);
        assert_eq!(cleanup_name.len(), 55);
        assert!(cleanup_name.contains("-cleanup-"));
        assert_ne!(cleanup_name, operator_name);
    }

    type Grant = (String, String, String, Vec<String>);

    /// Every grant of every Role or ClusterRole bound to `service_account`, as
    /// `(apiGroup, resource, verb, resourceNames)`.
    fn grants_bound_to(docs: &[YamlValue], service_account: &str) -> BTreeSet<Grant> {
        let bound: Vec<(&str, &str)> = docs
            .iter()
            .filter(|doc| {
                matches!(
                    yaml_str(doc, "kind"),
                    Some("RoleBinding" | "ClusterRoleBinding")
                )
            })
            .filter(|doc| {
                doc["subjects"].as_sequence().is_some_and(|subjects| {
                    subjects
                        .iter()
                        .any(|subject| subject["name"].as_str() == Some(service_account))
                })
            })
            .map(|doc| {
                (
                    doc["roleRef"]["kind"].as_str().unwrap(),
                    doc["roleRef"]["name"].as_str().unwrap(),
                )
            })
            .collect();
        let mut grants = BTreeSet::new();
        for (kind, name) in bound {
            let role = docs
                .iter()
                .find(|doc| yaml_str(doc, "kind") == Some(kind) && doc["metadata"]["name"] == name)
                .unwrap_or_else(|| panic!("{kind} {name} is bound but not rendered"));
            for rule in role["rules"].as_sequence().unwrap() {
                let names: Vec<String> = rule["resourceNames"]
                    .as_sequence()
                    .into_iter()
                    .flatten()
                    .map(|name| name.as_str().unwrap().to_owned())
                    .collect();
                for group in rule["apiGroups"].as_sequence().unwrap() {
                    for resource in rule["resources"].as_sequence().unwrap() {
                        for verb in rule["verbs"].as_sequence().unwrap() {
                            grants.insert((
                                group.as_str().unwrap().to_owned(),
                                resource.as_str().unwrap().to_owned(),
                                verb.as_str().unwrap().to_owned(),
                                names.clone(),
                            ));
                        }
                    }
                }
            }
        }
        grants
    }

    /// What the permission review shows for an install with `features`: the
    /// runtime rules those features select plus the access-request rules.
    fn reviewed_grants(features: &[OperatorFeature]) -> BTreeSet<Grant> {
        let mut grants: BTreeSet<_> =
            alien_permissions::operations::kubernetes::operator_runtime_rules()
                .into_iter()
                .filter(|rule| {
                    rule.feature
                        .is_none_or(|feature| features.contains(&feature))
                })
                .flat_map(|rule| {
                    rule.verbs.into_iter().map(move |verb| {
                        (rule.api_group.clone(), rule.resource.clone(), verb, vec![])
                    })
                })
                .collect();
        for (resource, verbs) in [
            (
                "alienaccessrequests",
                &["get", "list", "watch", "create", "update", "patch"][..],
            ),
            (
                "alienaccessrequests/status",
                &["get", "update", "patch"][..],
            ),
        ] {
            for verb in verbs {
                grants.insert((
                    "accessrequests.alien".to_owned(),
                    resource.to_owned(),
                    (*verb).to_owned(),
                    vec![],
                ));
            }
        }
        grants
    }

    fn product_release_values(log_mode: Option<&str>) -> String {
        let log_collector = log_mode
            .map(|mode| format!("logCollector:\n  enabled: true\n  mode: {mode}\n"))
            .unwrap_or_default();
        format!(
            "management:\n  url: https://manager.example.com\n{log_collector}remoteOperator:\n  enabled: true\n  existingSecret:\n    name: setup-owned\n    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n"
        )
    }

    fn rendered_product_release(chart: HelmChart, values: &str) -> Vec<YamlValue> {
        let mut files = chart.files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let rendered =
            crate::test_utils::helm_template_for_release(&files, Some(values), "customer-one");
        rendered.assert_ok("product release");
        parse_manifest_docs(&rendered.stdout)
    }

    /// The Remote Operator Deployment; a product release also renders the
    /// stack's own workloads.
    fn remote_operator_deployment(docs: &[YamlValue]) -> YamlValue {
        docs_by_kind(docs, "Deployment")
            .into_iter()
            .find(|deployment| {
                deployment["metadata"]["name"]
                    .as_str()
                    .is_some_and(|name| name.contains("-operator"))
            })
            .expect("Remote Operator Deployment")
    }

    #[test]
    fn standalone_operators_bind_exactly_the_reviewed_grants() {
        // No log collection: the Operator runtime rules and the access-request CRD.
        let docs = parse_manifest_docs(&operator_test_manifest());
        assert_eq!(
            grants_bound_to(&docs, "my-saas-operator"),
            reviewed_grants(&[])
        );
        let deployment = remote_operator_deployment(&docs);
        assert_eq!(
            operator_env_value(&deployment, "OPERATOR_DYNAMIC_CONTAINERS"),
            None
        );

        // Pod log collection adds `pods/log get` and nothing else.
        let docs = parse_manifest_docs(&operator_test_manifest_with_log_collector());
        assert_eq!(
            grants_bound_to(&docs, "my-saas-operator"),
            reviewed_grants(&[OperatorFeature::PodLogs])
        );
    }

    #[test]
    fn product_releases_bind_exactly_the_reviewed_grants() {
        // The Operator ServiceAccount shares the Remote Operator Deployment's name.
        // A product release also lets the Operator mark its own identity
        // ConfigMap initialized; that grant names the one ConfigMap.
        let bound_grants = |docs: &[YamlValue]| {
            let deployment = remote_operator_deployment(docs);
            let operator = deployment["metadata"]["name"].as_str().unwrap();
            assert!(
                operator.starts_with("customer-one-remote-operator-"),
                "{operator}"
            );
            let (named, unnamed): (BTreeSet<Grant>, BTreeSet<Grant>) =
                grants_bound_to(docs, operator)
                    .into_iter()
                    .partition(|(_, _, _, names)| !names.is_empty());
            let identity_marker = format!("{operator}-initialized");
            assert_eq!(
                named,
                ["get", "patch", "update"]
                    .map(|verb| (
                        String::new(),
                        "configmaps".to_owned(),
                        verb.to_owned(),
                        vec![identity_marker.clone()]
                    ))
                    .into_iter()
                    .collect()
            );
            unnamed
        };
        // Product installs retain cleanup access even without approved images.
        let docs = rendered_product_release(sample_product_chart(), &product_release_values(None));
        assert_eq!(
            bound_grants(&docs),
            reviewed_grants(&[OperatorFeature::DynamicContainers])
        );
        assert_eq!(
            operator_env_value(
                &remote_operator_deployment(&docs),
                "OPERATOR_DYNAMIC_CONTAINERS"
            ),
            Some("true")
        );

        // Pod API log collection binds the pod-log Role; the node collector does not.
        let docs = rendered_product_release(
            sample_product_chart_with_collector(true),
            &product_release_values(Some("podApi")),
        );
        assert_eq!(
            bound_grants(&docs),
            reviewed_grants(&[OperatorFeature::DynamicContainers, OperatorFeature::PodLogs])
        );
        let docs = rendered_product_release(
            sample_product_chart_with_collector(true),
            &product_release_values(Some("nodeAgent")),
        );
        assert_eq!(
            bound_grants(&docs),
            reviewed_grants(&[OperatorFeature::DynamicContainers])
        );

        // Approved images can run with the same retained access used for cleanup.
        let docs = rendered_product_release(
            product_chart_for_stack(&dynamic_container_stack(), true, None),
            &product_release_values(Some("podApi")),
        );
        assert_eq!(
            bound_grants(&docs),
            reviewed_grants(&[OperatorFeature::DynamicContainers, OperatorFeature::PodLogs])
        );
        assert_eq!(
            operator_env_value(
                &remote_operator_deployment(&docs),
                "OPERATOR_DYNAMIC_CONTAINERS"
            ),
            Some("true")
        );
        let dynamic_role = docs_by_kind(&docs, "Role")
            .into_iter()
            .find(|role| {
                yaml_path(role, &["metadata", "name"])
                    .and_then(YamlValue::as_str)
                    .is_some_and(|name| name.starts_with("alien-dc-"))
            })
            .expect("dynamic container Role");
        assert_eq!(dynamic_role["metadata"]["namespace"], "default");

        // Updating the same product release to an empty approval list must keep
        // every grant and the capability needed to suspend/delete old workloads.
        let withdrawn = rendered_product_release(
            sample_product_chart_with_collector(true),
            &product_release_values(Some("podApi")),
        );
        assert_eq!(bound_grants(&withdrawn), bound_grants(&docs));
        assert_eq!(
            operator_env_value(
                &remote_operator_deployment(&withdrawn),
                "OPERATOR_DYNAMIC_CONTAINERS"
            ),
            Some("true")
        );
    }

    #[test]
    fn product_restart_policy_leaves_the_operators_own_dynamic_workloads_alone() {
        use alien_operations_sdk::{KubernetesPermissionRule, KubernetesPermissions, RiskTier};
        let operation = KubernetesOperationPermissions {
            plugin: "restarter".into(),
            operation: "restart".into(),
            tier: RiskTier::Mutating,
            permissions: KubernetesPermissions {
                schema_version: 1,
                rules: vec![KubernetesPermissionRule {
                    api_group: "apps".into(),
                    resource: "deployments".into(),
                    verbs: vec!["patch".into()],
                    resource_names: vec![],
                    reason: "Restart workloads".into(),
                }],
            },
        };
        let chart =
            product_chart_with_operations(&dynamic_container_stack(), false, None, &[operation]);
        let mut files = chart.files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let values = r#"
management:
  url: https://manager.example.com
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#;
        let rendered = crate::test_utils::helm_template_with_api_versions(
            &files,
            Some(values),
            "customer-one",
            "tenant-ns",
            &["admissionregistration.k8s.io/v1/ValidatingAdmissionPolicy"],
        );
        rendered.assert_ok("product chart with a restart plugin");
        let docs = parse_manifest_docs(&rendered.stdout);
        let policy = docs_by_kind(&docs, "ValidatingAdmissionPolicy")
            .into_iter()
            .next()
            .expect("a restart policy");
        let conditions = policy["spec"]["matchConditions"].as_sequence().unwrap();
        assert_eq!(conditions.len(), 2, "{conditions:?}");
        assert_eq!(
            conditions[1]["expression"],
            "!(request.namespace == 'tenant-ns' && oldObject.metadata.?labels.orValue({}).exists(k, k == 'alien.dev/dynamic-deployment'))"
        );
        // The label the exemption reads is the one the Operator sets on its dynamic workloads.
        assert!(
            include_str!("../../alien-operator/src/loops/dynamic_containers/mod.rs")
                .contains("const OWNER_LABEL: &str = \"alien.dev/dynamic-deployment\";")
        );
    }

    fn restart_operation_for_product() -> KubernetesOperationPermissions {
        use alien_operations_sdk::{KubernetesPermissionRule, KubernetesPermissions, RiskTier};
        KubernetesOperationPermissions {
            plugin: "restarter".into(),
            operation: "restart".into(),
            tier: RiskTier::Mutating,
            permissions: KubernetesPermissions {
                schema_version: 1,
                rules: vec![KubernetesPermissionRule {
                    api_group: "apps".into(),
                    resource: "deployments".into(),
                    verbs: vec!["patch".into()],
                    resource_names: vec![],
                    reason: "Restart workloads".into(),
                }],
            },
        }
    }

    fn render_product_with_restart(extra_values: &str) -> Vec<serde_yaml::Value> {
        let chart = product_chart_with_operations(
            &dynamic_container_stack(),
            false,
            None,
            &[restart_operation_for_product()],
        );
        let mut files = chart.files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let values = format!(
            r#"
management:
  url: https://manager.example.com
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
{extra_values}"#
        );
        let rendered = crate::test_utils::helm_template_with_api_versions(
            &files,
            Some(&values),
            "customer-one",
            "tenant-ns",
            &["admissionregistration.k8s.io/v1/ValidatingAdmissionPolicy"],
        );
        rendered.assert_ok("product chart with a restart plugin");
        parse_manifest_docs(&rendered.stdout)
    }

    #[test]
    fn product_restart_policy_leaves_the_operators_own_deployment_to_self_update() {
        // Self-update moves the image of the Operator's own Deployment with an update that
        // changes more than a restart; the policy must not refuse it. Only that one object
        // is exempted, and only while self-update is on.
        let off = render_product_with_restart("");
        let off_policy = &docs_by_kind(&off, "ValidatingAdmissionPolicy")[0];
        assert_eq!(
            off_policy["spec"]["matchConditions"]
                .as_sequence()
                .unwrap()
                .len(),
            2
        );

        let on = render_product_with_restart("runtime:\n  image:\n    selfUpdate: true\n");
        let policy = &docs_by_kind(&on, "ValidatingAdmissionPolicy")[0];
        let conditions = policy["spec"]["matchConditions"].as_sequence().unwrap();
        assert_eq!(conditions.len(), 3, "{conditions:?}");
        assert_eq!(
            conditions[2]["expression"],
            "!(request.namespace == 'tenant-ns' && request.name == 'customer-one')"
        );
    }

    #[test]
    fn product_restart_policy_can_be_turned_off_and_renders_nothing_of_it() {
        let docs = render_product_with_restart("  workloadRestartPolicy: false\n");
        assert!(docs_by_kind(&docs, "ValidatingAdmissionPolicy").is_empty());
        assert!(docs_by_kind(&docs, "ValidatingAdmissionPolicyBinding").is_empty());
        for doc in &docs {
            assert_ne!(doc["metadata"]["namespace"], "default", "{doc:?}");
            let text = serde_yaml::to_string(doc).unwrap();
            assert!(
                !text.contains("restartedAt") && !text.contains("-restart-"),
                "{text}"
            );
        }
    }

    /// On a real cluster: a product chart's Operator may still update the workloads it created for
    /// dynamic containers, while the same account can change nothing but a restart elsewhere.
    #[test]
    #[ignore = "requires a disposable cluster (Kubernetes 1.30 or later) named by ALIEN_WORKLOAD_RESTART_KIND_CONTEXT"]
    fn product_chart_operator_updates_its_dynamic_workloads_but_only_restarts_others() {
        use alien_operations_sdk::{KubernetesPermissionRule, KubernetesPermissions, RiskTier};
        use std::{
            io::Write,
            process::{Command, Stdio},
        };
        let context = std::env::var("ALIEN_WORKLOAD_RESTART_KIND_CONTEXT")
            .expect("ALIEN_WORKLOAD_RESTART_KIND_CONTEXT names the cluster");
        let kubectl = |args: &[&str], stdin: Option<&str>| -> (bool, String) {
            let mut child = Command::new("kubectl")
                .args(["--context", &context])
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            if let Some(input) = stdin {
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(input.as_bytes())
                    .unwrap();
            }
            let output = child.wait_with_output().unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            println!("$ kubectl {}\n{}", args.join(" "), text.trim_end());
            (output.status.success(), text)
        };
        let operation = KubernetesOperationPermissions {
            plugin: "restarter".into(),
            operation: "restart".into(),
            tier: RiskTier::Mutating,
            permissions: KubernetesPermissions {
                schema_version: 1,
                rules: vec![KubernetesPermissionRule {
                    api_group: "apps".into(),
                    resource: "deployments".into(),
                    verbs: vec!["patch".into()],
                    resource_names: vec![],
                    reason: "Restart workloads".into(),
                }],
            },
        };
        let chart =
            product_chart_with_operations(&dynamic_container_stack(), false, None, &[operation]);
        let mut files = chart.files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let values = r#"
management:
  url: https://manager.example.com
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#;
        let namespace = "tenant-ns";
        let rendered = crate::test_utils::helm_template_with_api_versions(
            &files,
            Some(values),
            "customer-one",
            namespace,
            &["admissionregistration.k8s.io/v1/ValidatingAdmissionPolicy"],
        );
        rendered.assert_ok("product chart with a restart plugin");
        // The account, its roles and the policy; hook copies (uninstall, probe Job) are left out
        // and the binding hook is applied as an ordinary object.
        let mut applied = String::new();
        let mut cluster_scoped = Vec::new();
        let mut operator = String::new();
        for mut doc in parse_manifest_docs(&rendered.stdout) {
            let kind = yaml_str(&doc, "kind").unwrap_or_default().to_owned();
            let name = yaml_path(&doc, &["metadata", "name"])
                .and_then(YamlValue::as_str)
                .unwrap_or_default()
                .to_owned();
            let hook = yaml_path(&doc, &["metadata", "annotations", "helm.sh/hook"])
                .and_then(YamlValue::as_str)
                .unwrap_or_default()
                .to_owned();
            if !hook.is_empty() && !hook.contains("post-install")
                || kind == "Job"
                || kind == "Deployment"
            {
                continue;
            }
            if hook.contains("post-install") && name.ends_with("-probe") {
                continue;
            }
            if !matches!(
                kind.as_str(),
                "ServiceAccount"
                    | "Role"
                    | "RoleBinding"
                    | "ClusterRole"
                    | "ClusterRoleBinding"
                    | "ValidatingAdmissionPolicy"
                    | "ValidatingAdmissionPolicyBinding"
            ) {
                continue;
            }
            if kind == "ValidatingAdmissionPolicy" {
                let expression = doc["spec"]["matchConditions"][0]["expression"]
                    .as_str()
                    .unwrap();
                let first = expression.split('\'').nth(1).unwrap();
                operator = format!(
                    "system:serviceaccount:{namespace}:{}",
                    first.rsplit(':').next().unwrap()
                );
            }
            if kind.starts_with("Cluster") || kind.starts_with("Validating") {
                cluster_scoped.push(format!("{}/{name}", kind.to_lowercase()));
            }
            if let Some(metadata) = doc["metadata"].as_mapping_mut() {
                metadata.remove("annotations");
                // Like helm, honour an object that names its own namespace (the restart
                // probe's count Role lives in `default`); only objects without one go here.
                if !kind.starts_with("Cluster") && !kind.starts_with("Validating") {
                    if let Some(other) = metadata.get("namespace").and_then(YamlValue::as_str) {
                        if other != namespace {
                            cluster_scoped.push(format!(
                                "{}/{name} --namespace={other}",
                                kind.to_lowercase()
                            ));
                        }
                    }
                    metadata
                        .entry("namespace".into())
                        .or_insert_with(|| namespace.into());
                }
            }
            applied.push_str("---\n");
            applied.push_str(&serde_yaml::to_string(&doc).unwrap());
        }
        assert!(!operator.is_empty(), "the chart has a restart policy");
        struct Cleanup<'a>(&'a str, &'a [String], &'a str);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                for object in self.1 {
                    let _ = Command::new("kubectl")
                        .args(["--context", self.0, "delete"])
                        .args(object.split_whitespace())
                        .arg("--ignore-not-found")
                        .output();
                }
                let _ = Command::new("kubectl")
                    .args(["--context", self.0, "delete", "namespace", self.2])
                    .args(["--ignore-not-found", "--wait=true", "--timeout=120s"])
                    .output();
            }
        }
        let _cleanup = Cleanup(&context, &cluster_scoped, namespace);
        assert!(kubectl(&["create", "namespace", namespace], None).0);
        let (ok, text) = kubectl(&["apply", "-f", "-"], Some(&applied));
        assert!(ok, "apply the chart's objects: {text}");
        let workloads = format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: dynamic\n  namespace: {namespace}\n  labels:\n    alien.dev/dynamic-deployment: customer-one\nspec:\n  replicas: 0\n  selector: {{matchLabels: {{app: dynamic}}}}\n  template:\n    metadata: {{labels: {{app: dynamic}}}}\n    spec:\n      containers: [{{name: main, image: \"registry.k8s.io/pause:3.10\"}}]\n---\napiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: other\n  namespace: {namespace}\nspec:\n  replicas: 0\n  selector: {{matchLabels: {{app: other}}}}\n  template:\n    metadata: {{labels: {{app: other}}}}\n    spec:\n      containers: [{{name: main, image: \"registry.k8s.io/pause:3.10\"}}]\n"
        );
        assert!(kubectl(&["apply", "-f", "-"], Some(&workloads)).0);
        let as_operator = format!("--as={operator}");
        // The Operator updates with `replace` (its Role has `update`); `patch` is for restarts only.
        let replace = |name: &str, labelled: bool| {
            let labels = if labelled {
                "\n  labels:\n    alien.dev/dynamic-deployment: customer-one"
            } else {
                ""
            };
            let manifest = format!(
                "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {name}\n  namespace: {namespace}{labels}\nspec:\n  replicas: 0\n  selector: {{matchLabels: {{app: {name}}}}}\n  template:\n    metadata: {{labels: {{app: {name}}}}}\n    spec:\n      containers: [{{name: main, image: \"busybox\"}}]\n"
            );
            kubectl(&[&as_operator, "replace", "-f", "-"], Some(&manifest))
        };
        // Wait until the policy is enforced: an update of the unlabelled workload is refused.
        let started = std::time::Instant::now();
        let mut refused = false;
        while started.elapsed() < std::time::Duration::from_secs(30) {
            let (ok, text) = replace("other", false);
            if !ok && text.contains("ValidatingAdmissionPolicy") {
                refused = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        assert!(
            refused,
            "the policy refuses an image change of a workload the Operator did not create"
        );
        // The Operator's own dynamic workload can be updated: not the policy's business.
        let (ok, text) = replace("dynamic", true);
        assert!(ok, "a dynamic workload update is admitted: {text}");
        // Labelling an existing workload is itself refused (labels are frozen), so the exemption
        // cannot be gained by the Operator.
        let (ok, text) = replace("other", true);
        assert!(!ok && text.contains("ValidatingAdmissionPolicy"), "{text}");
        // A restart of the other workload still goes through.
        let (ok, text) = kubectl(
            &[
                &as_operator,
                "--namespace",
                namespace,
                "patch",
                "deployment/other",
                "--type=merge",
                "-p",
                r#"{"spec":{"template":{"metadata":{"annotations":{"kubectl.kubernetes.io/restartedAt":"2026-01-01T00:00:00Z"}}}}}"#,
            ],
            None,
        );
        assert!(ok, "a restart is admitted: {text}");
    }

    #[test]
    fn product_dynamic_role_name_follows_the_helm_release() {
        let mut files = product_chart_for_stack(&dynamic_container_stack(), false, None).files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let values = r#"
management:
  url: https://manager.example.com
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#;
        let mut names = Vec::new();
        for release in ["first-release", "second-release"] {
            let rendered =
                crate::test_utils::helm_template_for_release(&files, Some(values), release);
            rendered.assert_ok("dynamic Role in a product chart");
            let documents = parse_manifest_docs(&rendered.stdout);
            let name = docs_by_kind(&documents, "Role")
                .iter()
                .filter_map(|doc| yaml_path(doc, &["metadata", "name"]).and_then(YamlValue::as_str))
                .find(|name| name.starts_with("alien-dc-"))
                .expect("dynamic Role")
                .to_string();
            names.push(name);
        }
        assert_ne!(names[0], names[1]);
    }

    #[test]
    fn product_chart_identity_initialization_rbac_names_keep_release_identity_hash() {
        let mut files = sample_product_chart().files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let values = r#"
management:
  url: https://manager.example.com
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#;
        let render_names = |release_name: &str| {
            let rendered =
                crate::test_utils::helm_template_for_release(&files, Some(values), release_name);
            rendered.assert_ok("product Remote Operator identity-initialization RBAC");
            let documents = parse_manifest_docs(&rendered.stdout);
            let role = docs_by_kind(&documents, "Role")
                .into_iter()
                .find(|document| {
                    yaml_path(document, &["metadata", "name"])
                        .and_then(YamlValue::as_str)
                        .is_some_and(|name| name.contains("-identity-init-"))
                })
                .expect("identity-initialization Role");
            let role_binding = docs_by_kind(&documents, "RoleBinding")
                .into_iter()
                .find(|document| {
                    yaml_path(document, &["metadata", "name"])
                        .and_then(YamlValue::as_str)
                        .is_some_and(|name| name.contains("-identity-init-"))
                })
                .expect("identity-initialization RoleBinding");
            (
                yaml_path(&role, &["metadata", "name"])
                    .and_then(YamlValue::as_str)
                    .expect("identity-initialization Role name")
                    .to_string(),
                yaml_path(&role_binding, &["metadata", "name"])
                    .and_then(YamlValue::as_str)
                    .expect("identity-initialization RoleBinding name")
                    .to_string(),
                yaml_path(&role_binding, &["roleRef", "name"])
                    .and_then(YamlValue::as_str)
                    .expect("identity-initialization roleRef name")
                    .to_string(),
            )
        };

        let shared_prefix = "a".repeat(51);
        let first = render_names(&format!("{shared_prefix}aa"));
        let second = render_names(&format!("{shared_prefix}ab"));
        assert_eq!(first.0, first.1);
        assert_eq!(first.0, first.2);
        assert_eq!(second.0, second.1);
        assert_eq!(second.0, second.2);
        assert!(first.0.len() <= 63);
        assert!(second.0.len() <= 63);
        assert_ne!(first.0, second.0);
    }

    #[test]
    fn product_pod_log_role_names_fit_kubernetes_limits_and_keep_release_identity() {
        let mut files = sample_product_chart_with_collector(true).files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let values = r#"
management:
  url: https://manager.example.com
logCollector:
  enabled: true
  mode: podApi
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#;
        let render_name = |release_name: &str| {
            let rendered =
                crate::test_utils::helm_template_for_release(&files, Some(values), release_name);
            rendered.assert_ok("product Pod log role");
            let documents = parse_manifest_docs(&rendered.stdout);
            let role = docs_by_kind(&documents, "Role")
                .into_iter()
                .find(|role| {
                    role["metadata"]["name"]
                        .as_str()
                        .is_some_and(|name| name.ends_with("-pod-logs"))
                })
                .expect("Remote Operator Pod log Role");
            let role_name = role["metadata"]["name"].as_str().expect("role name");
            assert!(
                role_name.len() <= 63,
                "rendered Pod log role name is too long: {role_name}"
            );
            assert!(docs_by_kind(&documents, "RoleBinding")
                .into_iter()
                .any(|binding| binding["metadata"]["name"] == role["metadata"]["name"]));
            role_name.to_string()
        };
        let shared_prefix = "a".repeat(51);
        let first = render_name(&format!("{shared_prefix}aa"));
        let second = render_name(&format!("{shared_prefix}ab"));
        assert_ne!(first, second);
    }

    #[test]
    fn product_chart_remote_operator_removal_requires_the_exact_release_name() {
        let chart = sample_product_chart();
        let render = |values: &str| {
            crate::test_utils::helm_template_for_release(&chart.files, Some(values), "shop")
        };
        let has_rollback_guard = |manifest: &str| {
            docs_by_kind(&parse_manifest_docs(manifest), "Job")
                .iter()
                .any(|job| {
                    yaml_path(job, &["metadata", "annotations", "helm.sh/hook"])
                        .and_then(YamlValue::as_str)
                        == Some("pre-rollback")
                })
        };

        let wrong_release = render("remoteOperator:\n  confirmRemoval: other-release\n");
        assert!(!wrong_release.is_ok(), "{wrong_release:?}");
        assert!(
            wrong_release.stderr.contains(
                r#"remoteOperator.confirmRemoval is "other-release", but this release is "shop""#
            ),
            "{}",
            wrong_release.stderr
        );

        let enabled_with_confirmation = render(
            r#"
management:
  url: https://manager.example.com
remoteOperator:
  enabled: true
  confirmRemoval: shop
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#,
        );
        assert!(!enabled_with_confirmation.is_ok());
        assert!(
            enabled_with_confirmation.stderr.contains(
                "remoteOperator.confirmRemoval must be empty when Remote Operator is enabled"
            ),
            "{}",
            enabled_with_confirmation.stderr
        );

        // A plain disabled revision refuses rollback over a completed identity.
        let disabled = render("remoteOperator:\n  enabled: false\n");
        disabled.assert_ok("disabled product chart");
        assert!(has_rollback_guard(&disabled.stdout));

        // A confirmation with no completed identity to remove (here, no
        // cluster at all) keeps the rollback guard, so an install or bridge
        // upgrade confirmed early never becomes a guard-free rollback target.
        // The Kind lifecycle test covers removal of a completed identity.
        let removed = render("remoteOperator:\n  enabled: false\n  confirmRemoval: shop\n");
        removed.assert_ok("product chart with the Remote Operator removed");
        let documents = parse_manifest_docs(&removed.stdout);
        assert!(has_rollback_guard(&removed.stdout));
        assert!(docs_by_kind(&documents, "Deployment")
            .iter()
            .all(|document| {
                yaml_path(document, &["metadata", "name"])
                    .and_then(YamlValue::as_str)
                    .is_some_and(|name| !name.contains("-remote-operator-"))
            }));
        assert!(docs_by_kind(&documents, "Job").iter().any(|job| {
            yaml_path(job, &["metadata", "annotations", "helm.sh/hook"]).and_then(YamlValue::as_str)
                == Some("pre-delete")
        }));
        assert_eq!(
            documents,
            parse_manifest_docs(&disabled.stdout),
            "removal must leave the product resources exactly as a disabled render"
        );
    }

    #[test]
    fn product_chart_rejects_invalid_encryption_key_fingerprint() {
        let mut files = sample_product_chart().files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let rendered = crate::test_utils::helm_template(
            &files,
            Some(
                r#"
management:
  url: https://manager.example.com
remoteOperator:
  enabled: true
  existingSecret:
    name: setup-owned
    encryptionKeySha256: not-a-sha256
"#,
            ),
        );

        assert!(
            !rendered.is_ok(),
            "enabled Remote Operator values must reject a malformed encryption-key fingerprint"
        );
        assert!(
            format!("{}\n{}", rendered.stdout, rendered.stderr).contains("encryptionKeySha256"),
            "schema diagnostic must identify the malformed fingerprint: {rendered:?}"
        );
    }

    #[test]
    fn product_chart_requires_non_empty_decoded_external_credentials() {
        let checks = remote_operator_checks_tpl();

        for required_check in [
            "$syncToken := index $credentials.data \"sync-token\" | b64dec",
            "$encryptionKey := index $credentials.data \"encryption-key\" | b64dec",
            "if or (empty $syncToken) (empty $encryptionKey)",
        ] {
            assert!(
                checks.contains(required_check),
                "server-side Secret validation must include: {required_check}"
            );
        }
        assert!(checks.contains("non-empty sync-token and encryption-key values"));
        assert!(checks.contains("collector-token for nodeAgent logging"));
        assert!(checks.contains(".Values.logCollector.enabled"));
    }

    #[test]
    fn product_chart_allows_prepared_identity_rollback_to_clean_partial_resources() {
        let chart = sample_product_chart();
        let checks = &chart.files["templates/remote-operator-checks.yaml"];

        assert!(
            checks.contains(
                "$preparedIdentity := and $identityRecord (not $identityCompletion)"
            ) && checks.contains(
                "$safePreparedRollback := and (not .Values.remoteOperator.enabled) $preparedIdentity"
            ) && checks.contains("(not $safePreparedRollback)"),
            "disabled rollback must allow an exact-owned prepared installation to clean partial resources"
        );
    }

    #[test]
    fn product_chart_allows_prepared_retry_with_zero_resources_or_only_the_identity_pvc() {
        let chart = sample_product_chart();
        let checks = &chart.files["templates/remote-operator-checks.yaml"];

        assert!(checks
            .contains("$preparedRetry := and .Values.remoteOperator.enabled $preparedIdentity"));
        assert!(checks
            .contains("if and $preparedRetry (get $identityState \"otherManagedResourceExists\")"));
        assert!(checks.contains(
            "A prepared Remote Operator retry may reuse only its exact-release owned retained identity PVC"
        ));
        assert!(
            !checks.contains(
                "and $preparedRetry (not (get $identityState \"managedResourceExists\"))"
            ),
            "a prepared retry must remain live when the pre-hook succeeded before any managed resource was created"
        );
    }

    #[test]
    fn product_chart_uninstall_rejects_a_foreign_remote_operator_deployment() {
        let cleanup = remote_operator_cleanup_job_tpl();

        assert!(
            cleanup.contains(
                "if resource_exists deployment \"$resource_name\"; then\n                require_field deployment \"$resource_name\" '{.metadata.annotations.meta\\.helm\\.sh/release-name}' \"$release_name\" release-name"
            ) && cleanup.contains(
                "require_field deployment \"$resource_name\" '{.metadata.annotations.meta\\.helm\\.sh/release-namespace}' \"$namespace\" release-namespace"
            ) && cleanup.contains(
                "require_field deployment \"$resource_name\" '{.metadata.labels.app\\.kubernetes\\.io/managed-by}' \"$release_service\" managed-by"
            ) && cleanup.contains(
                "require_field deployment \"$resource_name\" '{.metadata.labels.app\\.kubernetes\\.io/instance}' \"$resource_name\" instance"
            ),
            "the retained identity path must reject a same-name foreign Deployment before Helm deletes it"
        );
    }

    #[test]
    fn product_chart_rejects_a_forged_mutable_prepared_marker() {
        let chart = sample_product_chart();
        let checks = &chart.files["templates/remote-operator-checks.yaml"];

        for required_contract in [
            "(not (default false $identityRecord.immutable))",
            "(ne (index $recordAnnotations \"helm.sh/hook\") \"pre-install,pre-upgrade\")",
            "(ne (index $recordAnnotations \"helm.sh/hook-weight\") \"-100\")",
            "(ne (index $recordAnnotations \"helm.sh/resource-policy\") \"keep\")",
            "(ne (index $recordLabels \"app.kubernetes.io/instance\") .Release.Name)",
            "(ne (len $recordData) 3)",
            "(ne (index $recordData \"version\") \"3\")",
        ] {
            assert!(
                checks.contains(required_contract),
                "prepared marker contract must reject a forged mutable record: {required_contract}"
            );
        }
        assert!(checks.contains("does not match the immutable prepared identity-record contract"));
    }

    #[test]
    fn runtime_scope_preserves_the_installed_value_unless_explicit() {
        for (explicit, installed, upgrade, stack_exists, expected) in [
            ("", "", false, false, Some("prepared001")),
            ("", "original-release", true, true, Some("original-release")),
            (
                "",
                "original-release",
                true,
                false,
                Some("original-release"),
            ),
            (
                "explicit001",
                "original-release",
                true,
                true,
                Some("explicit001"),
            ),
            ("", "", true, false, None),
            ("", "", true, true, Some("prepared001")),
            (
                "original-release",
                "",
                true,
                false,
                Some("original-release"),
            ),
        ] {
            let mut chart = sample_product_chart();
            chart.files.retain(|name, _| {
                !name.starts_with("templates/") || name == "templates/_helpers.tpl"
            });
            let helpers = chart.files.get_mut("templates/_helpers.tpl").unwrap();
            *helpers = helpers.replace(
                "lookup \"v1\" \"ConfigMap\" .Release.Namespace $scopeName",
                &format!("(dict \"data\" (dict \"labelValue\" \"{installed}\"))"),
            );
            if installed.is_empty() {
                *helpers = helpers.replace("(dict \"data\" (dict \"labelValue\" \"\"))", "dict");
            }
            *helpers = helpers.replace(
                "lookup \"v1\" \"ConfigMap\" .Release.Namespace (include \"deployment.fullname\" .)",
                if stack_exists {
                    "(dict \"metadata\" (dict \"name\" \"test-release\"))"
                } else {
                    "dict"
                },
            );
            chart.files.insert(
                "templates/scope-test.yaml".into(),
                "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: scope-test\ndata:\n  value: {{ include \"deployment.runtimeLabelValue\" . | quote }}\n".into(),
            );
            if upgrade {
                let template = chart.files.get_mut("templates/scope-test.yaml").unwrap();
                template.insert_str(0, "{{- $_ := set .Release \"IsUpgrade\" true -}}\n");
            }
            let values = format!(
                "serviceAccountPrefix: prepared001\nlogCollector:\n  scope:\n    deploymentLabelValue: {explicit:?}\n"
            );
            let rendered = crate::test_utils::helm_template(&chart.files, Some(&values));
            if let Some(expected) = expected {
                rendered.assert_ok("runtime scope precedence");
                let docs = parse_manifest_docs(&rendered.stdout);
                assert_eq!(docs[0]["data"]["value"], expected);
            } else {
                assert!(!rendered.is_ok());
                assert!(rendered
                    .stderr
                    .contains("Set logCollector.scope.deploymentLabelValue=<current label>"));
            }
        }
    }

    #[test]
    fn prepared_prefix_matches_runtime_log_and_cleanup_scopes() {
        let chart = sample_product_chart();
        for (extra, expected) in [
            ("", "prepared001"),
            ("    deploymentLabelValue: explicit001\n", "explicit001"),
        ] {
            let values = format!(
                "serviceAccountPrefix: prepared001\nlogCollector:\n  enabled: true\n  mode: podApi\n  scope:\n    deploymentLabelKey: alien.dev/deployment\n{extra}"
            );
            let rendered = crate::test_utils::helm_template(&chart.files, Some(&values));
            rendered.assert_ok("prepared deployment scopes");
            let documents = parse_manifest_docs(&rendered.stdout);
            let runtime = docs_by_kind(&documents, "Deployment")
                .into_iter()
                .find(|doc| operator_env_value(doc, "OPERATOR_RESOURCE_PREFIX").is_some())
                .expect("runtime Deployment");
            assert_eq!(
                operator_env_value(&runtime, "OPERATOR_RESOURCE_PREFIX"),
                Some("prepared001")
            );
            assert_eq!(
                operator_env_value(&runtime, "ALIEN_RUNTIME_DEPLOYMENT_LABEL_VALUE"),
                Some(expected)
            );
            assert_eq!(
                operator_env_value(&runtime, "OPERATOR_POD_LOG_LABEL_VALUE"),
                Some("prepared001")
            );
            let scope = docs_by_kind(&documents, "ConfigMap")
                .into_iter()
                .find(|doc| doc["metadata"]["labels"]["alien.dev/runtime-cleanup-scope"] == "v2")
                .expect("immutable cleanup scope");
            assert_eq!(scope["data"]["labelValue"], expected);
            assert_eq!(scope["immutable"], true);
        }
    }

    #[test]
    fn selected_pod_logs_render_without_node_collector() {
        let registry = HelmRegistry::built_in();
        let chart = generate_helm_chart(
            &sample_stack(),
            HelmOptions {
                registry: &registry,
                stack_settings: StackSettings::default(),
                chart_name: "sample-stack".to_string(),
            },
        )
        .expect("chart should render");
        let values = r#"
logCollector:
  enabled: true
  mode: podApi
  scope:
    deploymentLabelValue: e2e123
"#;
        crate::test_utils::helm_template_and_validate(&chart.files, Some(values))
            .assert_ok("helm template namespaced Pod logs");
        let rendered = crate::test_utils::helm_template(&chart.files, Some(values));
        rendered.assert_ok("helm render namespaced Pod logs");
        let documents = parse_manifest_docs(&rendered.stdout);
        assert!(docs_by_kind(&documents, "DaemonSet").is_empty());
        assert!(!rendered.stdout.contains("hostPath:"));
        assert!(!rendered.stdout.contains("collector-token"));
        let runtime = docs_by_kind(&documents, "Deployment")
            .into_iter()
            .next()
            .expect("runtime Deployment");
        assert_eq!(
            operator_env_value(&runtime, "OPERATOR_POD_LOG_LABEL_KEY"),
            Some("alien.dev/deployment")
        );
        assert_eq!(
            operator_env_value(&runtime, "OPERATOR_POD_LOG_MAX_STREAMS"),
            Some("32")
        );
        assert_eq!(
            operator_env_value(&runtime, "OPERATOR_POD_LOG_LABEL_VALUE"),
            Some("test-release")
        );
        let roles = docs_by_kind(&documents, "Role");
        assert!(roles
            .iter()
            .any(|role| role["rules"]
                .as_sequence()
                .is_some_and(|rules| rules.iter().any(|rule| {
                    rule["resources"] == serde_yaml::to_value(["pods/log"]).expect("resource")
                        && rule["verbs"] == serde_yaml::to_value(["get"]).expect("verb")
                }))));
        let changed = crate::test_utils::helm_template(
            &chart.files,
            Some(&values.replace(
                "deploymentLabelValue: e2e123",
                "deploymentLabelValue: e2e456",
            )),
        );
        changed.assert_ok("changed Pod log scope");
        let changed_documents = parse_manifest_docs(&changed.stdout);
        let changed_runtime = docs_by_kind(&changed_documents, "Deployment")
            .into_iter()
            .next()
            .expect("changed runtime Deployment");
        assert_ne!(
            runtime["spec"]["template"]["metadata"]["annotations"]["checksum/pod-log-scope"],
            changed_runtime["spec"]["template"]["metadata"]["annotations"]
                ["checksum/pod-log-scope"]
        );
        assert_eq!(
            operator_env_value(&changed_runtime, "OPERATOR_POD_LOG_LABEL_VALUE"),
            Some("test-release")
        );
    }

    #[test]
    fn offline_pod_api_render_checks_both_collector_generations() {
        let mut files = sample_product_chart_with_collector(true).files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        for remote_enabled in [false, true] {
            let values = format!(
                r#"
management:
  url: https://manager.example.test
logCollector:
  enabled: true
  mode: nodeAgent
remoteOperator:
  enabled: {remote_enabled}
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#
            );
            let node_agent = crate::test_utils::helm_template(&files, Some(&values));
            node_agent.assert_ok("render node collector offline");
            let node_docs = parse_manifest_docs(&node_agent.stdout);
            let collectors = docs_by_kind(&node_docs, "DaemonSet");
            assert_eq!(collectors.len(), 1);
            let replacement_name = collectors[0]["metadata"]["name"].as_str().unwrap();
            let legacy_name = collectors[0]["spec"]["template"]["spec"]["serviceAccountName"]
                .as_str()
                .unwrap();
            assert_ne!(legacy_name, replacement_name);
            let pod_api = crate::test_utils::helm_template(
                &files,
                Some(&values.replace("mode: nodeAgent", "mode: podApi")),
            );
            pod_api.assert_ok("render Pod API collector offline");
            let pod_docs = parse_manifest_docs(&pod_api.stdout);
            assert!(docs_by_kind(&pod_docs, "DaemonSet").is_empty());
            let operators = docs_by_kind(&pod_docs, "Deployment");
            let readers: Vec<_> = operators
                .iter()
                .filter(|deployment| {
                    operator_env_value(deployment, "OPERATOR_POD_LOG_LEGACY_DAEMONSET").is_some()
                })
                .collect();
            assert_eq!(readers.len(), 1);
            assert_eq!(
                operator_env_value(readers[0], "OPERATOR_POD_LOG_LEGACY_DAEMONSET"),
                Some(legacy_name)
            );
            assert_eq!(
                operator_env_value(readers[0], "OPERATOR_POD_LOG_REPLACEMENT_DAEMONSET"),
                Some(replacement_name)
            );
        }
    }

    #[test]
    fn node_collector_selectors_do_not_match_other_workloads() {
        let mut files = sample_product_chart_with_collector(true).files;
        files.shift_remove("templates/remote-operator-checks.yaml");
        let long_fullname = format!("{}-logs-v2", "a".repeat(55));
        for (remote_enabled, runtime_name, fullname) in [
            (false, "operator", ""),
            (true, "operator", ""),
            (false, "log-collector", ""),
            (false, "lifecycle-hook", ""),
            (false, "operator", long_fullname.as_str()),
        ] {
            let values = format!(
                r#"
nameOverride: {runtime_name}
fullnameOverride: "{fullname}"
management:
  url: https://manager.example.test
logCollector:
  enabled: true
  mode: nodeAgent
runtime:
  pdb:
    enabled: true
  networkPolicy:
    enabled: true
heartbeat:
  collection:
    nodes:
      enabled: true
clusterBootstrap:
  metricsServer:
    enabled: true
remoteOperator:
  enabled: {remote_enabled}
  existingSecret:
    name: setup-owned
    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
"#
            );
            let rendered = crate::test_utils::helm_template(&files, Some(&values));
            rendered.assert_ok("collector selector isolation");
            let docs = parse_manifest_docs(&rendered.stdout);
            let mut resource_names = BTreeSet::new();
            for doc in &docs {
                let resource = (
                    doc["kind"].as_str().unwrap(),
                    doc["metadata"]["namespace"].as_str().unwrap_or("default"),
                    doc["metadata"]["name"].as_str().unwrap(),
                );
                assert!(
                    resource_names.insert(resource),
                    "duplicate Kubernetes resource: {resource:?}"
                );
            }
            let workloads: Vec<_> = docs
                .iter()
                .filter(|doc| {
                    matches!(
                        yaml_str(doc, "kind"),
                        Some("Deployment" | "DaemonSet" | "StatefulSet" | "Job")
                    )
                })
                .collect();
            assert_eq!(docs_by_kind(&docs, "DaemonSet").len(), 1);
            for doc in &docs {
                let selector = match yaml_str(doc, "kind") {
                    Some("Deployment" | "DaemonSet" | "StatefulSet" | "PodDisruptionBudget") => {
                        &doc["spec"]["selector"]["matchLabels"]
                    }
                    Some("Service") => &doc["spec"]["selector"],
                    Some("NetworkPolicy") => &doc["spec"]["podSelector"]["matchLabels"],
                    _ => continue,
                };
                let selector = selector.as_mapping().expect("non-empty label selector");
                assert!(!selector.is_empty());
                let selected: Vec<_> = workloads
                    .iter()
                    .filter(|workload| {
                        let namespace = |resource: &YamlValue| {
                            resource["metadata"]["namespace"]
                                .as_str()
                                .unwrap_or("default")
                                .to_string()
                        };
                        let labels = &workload["spec"]["template"]["metadata"]["labels"];
                        namespace(doc) == namespace(workload)
                            && selector
                                .iter()
                                .all(|(key, value)| labels.get(key) == Some(value))
                    })
                    .collect();
                assert_eq!(
                    selected.len(),
                    1,
                    "{}/{} must select exactly its intended workload, remote enabled={remote_enabled}",
                    doc["kind"].as_str().unwrap(),
                    doc["metadata"]["name"].as_str().unwrap(),
                );
                if matches!(
                    yaml_str(doc, "kind"),
                    Some("Deployment" | "DaemonSet" | "StatefulSet")
                ) {
                    assert_eq!(
                        selected[0]["metadata"], doc["metadata"],
                        "workload must select its own Pods"
                    );
                }
            }
        }
    }

    #[test]
    fn node_collector_renders_without_pod_log_reader() {
        let chart = sample_product_chart_with_collector(true);
        let values = r#"
management:
  url: https://manager.example.com
logCollector:
  enabled: true
  mode: nodeAgent
"#;
        let rendered = crate::test_utils::helm_template(&chart.files, Some(values));
        rendered.assert_ok("node collector chart render");
        let docs = parse_manifest_docs(&rendered.stdout);
        let daemonsets = docs_by_kind(&docs, "DaemonSet");
        assert_eq!(daemonsets.len(), 1);
        assert_eq!(
            daemonsets[0]["spec"]["template"]["spec"]["containers"][0]["image"],
            "fluent/fluent-bit:3.2@sha256:d6dec000c4929a439562525728c708f6e99800d7ddc82efd6aa4f45f3a20b562"
        );
        assert!(docs_by_kind(&docs, "Role").iter().all(|role| {
            !role["rules"].as_sequence().is_some_and(|rules| {
                rules
                    .iter()
                    .any(|rule| rule["resources"] == serde_yaml::to_value(["pods/log"]).unwrap())
            })
        }));
        let remote = docs_by_kind(&docs, "Deployment")
            .into_iter()
            .find(|deployment| {
                operator_env_value(deployment, "OPERATOR_OWNED_SECRET_KEYS")
                    .is_some_and(|keys| keys.contains("collector-token=token48"))
            })
            .expect("node collector receiver");
        assert_eq!(operator_env_value(&remote, "COLLECTOR_TOKEN_FILE"), None);
        assert_eq!(
            operator_env_value(&remote, "OPERATOR_POD_LOG_LABEL_KEY"),
            None
        );
        // The collector token is a value the Operator creates, never one the chart renders.
        let token_reference = &daemonsets[0]["spec"]["template"]["spec"]["containers"][0]["env"][0]
            ["valueFrom"]["secretKeyRef"];
        assert_eq!(token_reference["name"], "test-release-operator");
        assert_eq!(token_reference["key"], "collector-token");
        assert!(docs_by_kind(&docs, "Secret")
            .iter()
            .all(|secret| secret["stringData"]["collector-token"].is_null()
                && secret["data"]["collector-token"].is_null()));
        // An earlier install's collector token is accepted so an upgrade can carry it; a new
        // install renders it nowhere.
        let with_token =
            values.replace("mode: nodeAgent", "mode: nodeAgent\n  token: earlier-token");
        let accepted = crate::test_utils::helm_template(&chart.files, Some(&with_token));
        accepted.assert_ok("earlier collector token");
        assert!(!accepted.stdout.contains("earlier-token"));

        let mut remote_files = chart.files.clone();
        remote_files.shift_remove("templates/remote-operator-checks.yaml");
        let remote_values = format!(
            "{values}\nremoteOperator:\n  enabled: true\n  existingSecret:\n    name: setup-owned\n    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n"
        );
        let remote_rendered = crate::test_utils::helm_template(&remote_files, Some(&remote_values));
        remote_rendered.assert_ok("remote node collector chart render");
        let remote_docs = parse_manifest_docs(&remote_rendered.stdout);
        assert_eq!(docs_by_kind(&remote_docs, "DaemonSet").len(), 1);
        let remote_daemonset = docs_by_kind(&remote_docs, "DaemonSet")[0].clone();
        assert_eq!(
            remote_daemonset["spec"]["template"]["spec"]["containers"][0]["image"],
            "fluent/fluent-bit:3.2@sha256:d6dec000c4929a439562525728c708f6e99800d7ddc82efd6aa4f45f3a20b562"
        );
        let scoped_values = remote_values.replace(
            "mode: nodeAgent",
            "mode: nodeAgent\n  scope:\n    deploymentLabelValue: other",
        );
        let scoped = crate::test_utils::helm_template(&remote_files, Some(&scoped_values));
        scoped.assert_ok("changed Remote Operator node collector scope");
        let scoped_docs = parse_manifest_docs(&scoped.stdout);
        let scoped_daemonset = docs_by_kind(&scoped_docs, "DaemonSet")[0].clone();
        assert_ne!(
            remote_daemonset["spec"]["template"]["metadata"]["annotations"]
                ["checksum/log-collector-scope"],
            scoped_daemonset["spec"]["template"]["metadata"]["annotations"]
                ["checksum/log-collector-scope"]
        );
        let revised_values = remote_values.replace(
            "  existingSecret:\n",
            "  collectorTokenRevision: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n  existingSecret:\n",
        );
        let revised = crate::test_utils::helm_template(&remote_files, Some(&revised_values));
        revised.assert_ok("rotated Remote Operator node collector credential");
        let revised_docs = parse_manifest_docs(&revised.stdout);
        let revised_operator = docs_by_kind(&revised_docs, "Deployment")
            .into_iter()
            .find(|deployment| operator_env_value(deployment, "COLLECTOR_TOKEN_FILE").is_some())
            .expect("revised Remote Operator receiver");
        assert_eq!(
            operator_env_value(&revised_operator, "COLLECTOR_TOKEN_REVISION"),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        let revised_collector = docs_by_kind(&revised_docs, "DaemonSet")[0].clone();
        assert_eq!(
            revised_collector["spec"]["template"]["spec"]["containers"][0]["env"][1]["value"],
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
    }

    /// Render `chart` as an upgrade with `installed` standing in for the cluster's Secrets
    /// (`name -> data`, values base64-encoded). Helm's offline `lookup` is empty, so the
    /// migration's reads are pointed at a values map instead.
    fn render_upgrade_with_installed_secrets(
        chart: &HelmChart,
        values: &str,
        installed: serde_json::Value,
    ) -> crate::test_utils::LinterRun {
        let mut files = chart.files.clone();
        files.shift_remove("values.schema.json");
        files.shift_remove("templates/remote-operator-checks.yaml");
        let template = files.get_mut("templates/migration-secret.yaml").unwrap();
        for (call, name) in [
            (
                "lookup \"v1\" \"Secret\" .Release.Namespace (include \"deployment.fullname\" .)",
                "(include \"deployment.fullname\" .)",
            ),
            (
                "lookup \"v1\" \"Secret\" .Release.Namespace (include \"deployment.operatorSecretName\" .)",
                "(include \"deployment.operatorSecretName\" .)",
            ),
            (
                "lookup \"v1\" \"Secret\" $.Release.Namespace $database.name",
                "$database.name",
            ),
            (
                "lookup \"v1\" \"Secret\" .Release.Namespace $external",
                "$external",
            ),
        ] {
            assert!(template.contains(call), "{call}");
            *template = template.replace(
                call,
                &format!("(get (default dict $.Values.installedSecrets) {name})"),
            );
        }
        let secrets: serde_json::Map<String, serde_json::Value> = installed
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, data)| (name.clone(), serde_json::json!({ "data": data })))
            .collect();
        let values = format!(
            "{values}\ninstalledSecrets: {}\n",
            serde_json::Value::Object(secrets)
        );
        crate::test_utils::helm_template_for_release_as_upgrade(&files, Some(&values), "app")
    }

    fn database_stack() -> Stack {
        Stack::new("shop".into())
            .add(
                alien_core::Postgres::new("main".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build()
    }

    const OLD_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn b64(text: &str) -> String {
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, text)
    }

    fn migration_data(rendered: &crate::test_utils::LinterRun) -> Option<serde_json::Value> {
        let docs = parse_manifest_docs(&rendered.stdout);
        docs_by_kind(&docs, "Secret")
            .into_iter()
            .find(|secret| secret["metadata"]["name"] == "app-migration")
            .map(|secret| serde_json::to_value(&secret["data"]).unwrap())
    }

    const MIGRATION_VALUES: &str = "management:\n  token: ax_test\n  url: https://manager.example.test\n  deploymentId: dep_test\nlogCollector:\n  enabled: true\n  mode: nodeAgent\n  scope:\n    deploymentLabelValue: shop\npostgres:\n  main:\n    enabled: true\n    recordedImage: pgvector/pgvector:pg17-bookworm\n";

    #[test]
    fn migration_carries_what_the_earlier_chart_installed_and_generates_nothing() {
        let chart = product_chart_for_stack(&database_stack(), true, None);
        // The database Secret's name comes from the render itself.
        let first = crate::test_utils::helm_template_for_release(
            &chart.files,
            Some(MIGRATION_VALUES),
            "app",
        );
        first.assert_ok("new install");
        // A new install has no earlier values to carry.
        assert!(migration_data(&first).is_none());
        let docs = parse_manifest_docs(&first.stdout);
        let database = docs_by_kind(&docs, "StatefulSet")[0]["metadata"]["name"]
            .as_str()
            .unwrap()
            .to_string();

        let installed = serde_json::json!({
            "app": {
                "encryption-key": b64(OLD_KEY),
                "collector-token": b64("old-collector-token"),
                "sync-token": b64("irrelevant"),
            },
            database.as_str(): { "password": b64("old-database-password") },
        });
        let upgraded = render_upgrade_with_installed_secrets(&chart, MIGRATION_VALUES, installed);
        upgraded.assert_ok("upgrade that migrates");
        // Exactly the installed values, byte for byte; nothing else.
        assert_eq!(
            migration_data(&upgraded),
            Some(serde_json::json!({
                "encryption-key": b64(OLD_KEY),
                "collector-token": b64("old-collector-token"),
                "postgres-main-password": b64("old-database-password"),
            }))
        );
        // The Operator reads it, and the render itself is the same every time.
        let operator = docs_by_kind(&parse_manifest_docs(&upgraded.stdout), "Deployment")
            .into_iter()
            .find(|deployment| {
                deployment["spec"]["template"]["spec"]["containers"][0]["name"] == "operator"
            })
            .unwrap();
        assert_eq!(
            operator_env_value(&operator, "OPERATOR_MIGRATION_SECRET"),
            Some("app-migration")
        );

        // Nothing installed: nothing is invented.
        let empty =
            render_upgrade_with_installed_secrets(&chart, MIGRATION_VALUES, serde_json::json!({}));
        empty.assert_ok("upgrade with nothing to carry");
        assert!(migration_data(&empty).is_none());
        assert!(!empty.stdout.contains("encryption-key:"));

        // Only what exists is carried.
        let partial = render_upgrade_with_installed_secrets(
            &chart,
            MIGRATION_VALUES,
            serde_json::json!({ "app": { "encryption-key": b64(OLD_KEY) } }),
        );
        partial.assert_ok("partial upgrade");
        assert_eq!(
            migration_data(&partial),
            Some(serde_json::json!({ "encryption-key": b64(OLD_KEY) }))
        );
    }

    #[test]
    fn a_runtime_encryption_key_given_reaches_the_operator_and_renders_the_same_every_time() {
        let chart = product_chart_for_stack(&database_stack(), true, None);
        let values = format!("{MIGRATION_VALUES}runtime:\n  encryption:\n    key: {OLD_KEY}\n");
        let render = || {
            let rendered =
                crate::test_utils::helm_template_for_release(&chart.files, Some(&values), "app");
            rendered.assert_ok("install with a given key");
            rendered
        };
        let first = render();
        assert_eq!(first.stdout, render().stdout, "two renders differ");
        // It reaches the Operator in the Secret the Operator reads, and only there.
        assert_eq!(
            migration_data(&first),
            Some(serde_json::json!({ "encryption-key": b64(OLD_KEY) }))
        );
        assert!(
            !first.stdout.contains(&format!("{OLD_KEY}\n")),
            "key in plain text"
        );
        // No key given: a new install renders no migration Secret; the Operator creates the key.
        let none = crate::test_utils::helm_template_for_release(
            &chart.files,
            Some(MIGRATION_VALUES),
            "app",
        );
        none.assert_ok("install without a key");
        assert!(migration_data(&none).is_none());
    }

    #[test]
    fn a_runtime_encryption_key_that_differs_from_the_installed_one_is_refused() {
        let chart = product_chart_for_stack(&database_stack(), false, None);
        let other = "f".repeat(64);
        let values = format!("{MIGRATION_VALUES}runtime:\n  encryption:\n    key: {other}\n");
        for installed in [
            serde_json::json!({ "app": { "encryption-key": b64(OLD_KEY) } }),
            serde_json::json!({ "app-operator": { "encryption-key": b64(OLD_KEY) } }),
        ] {
            let rendered = render_upgrade_with_installed_secrets(&chart, &values, installed);
            assert!(
                matches!(rendered.status, crate::test_utils::LinterStatus::Failed(_)),
                "{}",
                rendered.stdout
            );
            assert!(
                rendered
                    .stderr
                    .contains("Changing the runtime encryption key"),
                "{}",
                rendered.stderr
            );
        }
        // The installed key given again is accepted and carried unchanged.
        let same = format!("{MIGRATION_VALUES}runtime:\n  encryption:\n    key: {OLD_KEY}\n");
        let rendered = render_upgrade_with_installed_secrets(
            &chart,
            &same,
            serde_json::json!({ "app": { "encryption-key": b64(OLD_KEY) } }),
        );
        rendered.assert_ok("the same key");
        assert_eq!(
            migration_data(&rendered),
            Some(serde_json::json!({ "encryption-key": b64(OLD_KEY) }))
        );
    }

    #[test]
    fn migration_keeps_the_key_the_operator_already_has_and_refuses_a_different_one() {
        let chart = product_chart_for_stack(&database_stack(), false, None);
        let carried = serde_json::json!({
            "app": { "encryption-key": b64(OLD_KEY) },
            "app-operator": { "encryption-key": b64(OLD_KEY) },
        });
        let rendered = render_upgrade_with_installed_secrets(&chart, MIGRATION_VALUES, carried);
        rendered.assert_ok("the Operator already has the key");
        // It is not carried a second time, so the migration Secret goes away.
        assert!(migration_data(&rendered).is_none());

        let other = "f".repeat(64);
        for installed in [
            serde_json::json!({
                "app": { "encryption-key": b64(OLD_KEY) },
                "app-operator": { "encryption-key": b64(&other) },
            }),
            serde_json::json!({ "app": { "encryption-key": b64("not-a-key") } }),
        ] {
            let refused =
                render_upgrade_with_installed_secrets(&chart, MIGRATION_VALUES, installed);
            assert!(!refused.is_ok(), "{}", refused.stdout);
        }
    }

    /// An earlier GitOps install keeps its key in a Secret it names in the values. The upgrade
    /// carries that key unchanged, and its management token Secret is still the credential.
    #[test]
    fn migration_reads_the_secret_an_earlier_install_named_and_generates_nothing() {
        let chart = product_chart_for_stack(&database_stack(), false, None);
        let values = MIGRATION_VALUES.replace("  token: ax_test\n", "  token: \"\"\n  existingSecret:\n    name: installer-credentials\n    tokenKey: sync-token\n")
            + "runtime:\n  encryption:\n    existingSecret:\n      name: team-keys\n      key: runtime-key\n";
        let rendered = render_upgrade_with_installed_secrets(
            &chart,
            &values,
            serde_json::json!({ "team-keys": { "runtime-key": b64(OLD_KEY) } }),
        );
        rendered.assert_ok("earlier GitOps install");
        assert_eq!(
            migration_data(&rendered),
            Some(serde_json::json!({ "encryption-key": b64(OLD_KEY) }))
        );
        // The credential still comes from the Secret the values name, and the Operator is told
        // where to read the token.
        assert!(rendered
            .stdout
            .contains("secretName: installer-credentials"));
        assert!(rendered.stdout.contains("name: SYNC_TOKEN_FILE"));
        // Without the Secret nothing is carried, and nothing is made up.
        let missing = render_upgrade_with_installed_secrets(&chart, &values, serde_json::json!({}));
        missing.assert_ok("named Secret absent");
        assert!(migration_data(&missing).is_none());
    }

    #[test]
    fn an_enrollment_code_secret_needs_persistent_runtime_storage() {
        let chart = product_chart_for_stack(&database_stack(), false, None);
        let values = "management:\n  url: https://manager.example.test\n  deploymentId: dep_test\n  audience: manager.example.test\n  enrollmentCodeSecret:\n    name: enrollment\n    key: code\nruntime:\n  data:\n    persistence:\n      enabled: false\n";
        let refused =
            crate::test_utils::helm_template_for_release(&chart.files, Some(values), "app");
        assert!(!refused.is_ok(), "{}", refused.stdout);
        assert!(
            refused
                .stderr
                .contains("runtime.data.persistence.enabled=true"),
            "{}",
            refused.stderr
        );
    }

    #[test]
    fn the_database_checks_the_data_directory_version_before_starting() {
        let chart = product_chart_for_stack(&database_stack(), false, None);
        let rendered = crate::test_utils::helm_template_for_release(
            &chart.files,
            Some(MIGRATION_VALUES),
            "app",
        );
        rendered.assert_ok("database render");
        let docs = parse_manifest_docs(&rendered.stdout);
        let init =
            &docs_by_kind(&docs, "StatefulSet")[0]["spec"]["template"]["spec"]["initContainers"][0];
        assert_eq!(init["name"], "check-data-version");
        let script = init["args"][0].as_str().unwrap();
        assert!(script.contains("PG_VERSION"));
        assert!(script.contains("!= \"17\""), "{script}");
    }

    /// A release with the Remote Operator still has a runtime Operator and its databases, and the
    /// earlier chart generated their values the same way. They are carried too.
    #[test]
    fn migration_also_runs_when_the_remote_operator_is_enabled() {
        let chart = product_chart_for_stack(&database_stack(), false, None);
        let values = format!(
            "{MIGRATION_VALUES}remoteOperator:\n  enabled: true\n  existingSecret:\n    name: setup-owned\n    encryptionKeySha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n"
        );
        let rendered = render_upgrade_with_installed_secrets(
            &chart,
            &values,
            serde_json::json!({ "app": { "encryption-key": b64(OLD_KEY) } }),
        );
        rendered.assert_ok("remote operator upgrade");
        assert_eq!(
            migration_data(&rendered),
            Some(serde_json::json!({ "encryption-key": b64(OLD_KEY) }))
        );
    }

    #[test]
    fn the_cleanup_job_runs_when_argo_cd_deletes_the_application() {
        let chart = sample_product_chart();
        let rendered = crate::test_utils::helm_template(
            &chart.files,
            Some("management:\n  token: ax_test\n  url: https://manager.example.test\n  deploymentId: dep_test\n"),
        );
        rendered.assert_ok("render");
        let docs = parse_manifest_docs(&rendered.stdout);
        let cleanup = docs_by_kind(&docs, "Job")
            .into_iter()
            .find(|job| {
                job["metadata"]["annotations"]["helm.sh/hook"] == "pre-delete"
                    && job["metadata"]["name"]
                        .as_str()
                        .is_some_and(|name| name.ends_with("-cleanup"))
            })
            .expect("runtime cleanup Job");
        let annotations = &cleanup["metadata"]["annotations"];
        assert_eq!(annotations["argocd.argoproj.io/hook"], "PreDelete");
        assert_eq!(
            annotations["argocd.argoproj.io/hook-delete-policy"],
            "HookSucceeded"
        );
    }

    fn setup_values_with_key(key: &str) -> Result<String> {
        let stack_state =
            alien_core::StackState::with_resource_prefix(Platform::Kubernetes, "e2e123".into());
        render_manager_fetch_values(ManagerFetchHelmValuesOptions {
            deployment_id: "dep_123",
            deployment_name: "deployment",
            manager_url: "https://management.example.com",
            runtime_encryption_key: key,
            credential: ManagementCredential::Token("token"),
            stack: &sample_stack(),
            stack_state: &stack_state,
            stack_settings: &StackSettings::default(),
            base_platform: Some(Platform::Aws),
            region: Some("us-east-1"),
            gcp_project_id: None,
            azure_location: None,
        })
    }

    #[test]
    fn registered_setup_values_carry_the_runtime_encryption_key_given() {
        let values = setup_values_with_key(TEST_RUNTIME_ENCRYPTION_KEY).unwrap();
        assert_eq!(
            yaml_path(
                &serde_yaml::from_str::<YamlValue>(&values).unwrap(),
                &["runtime", "encryption", "key"]
            )
            .and_then(YamlValue::as_str),
            Some(TEST_RUNTIME_ENCRYPTION_KEY)
        );
        // The same inputs give the same values file.
        assert_eq!(
            values,
            setup_values_with_key(TEST_RUNTIME_ENCRYPTION_KEY).unwrap()
        );
    }

    #[test]
    fn registered_setup_values_bind_the_bucket_the_setup_created() {
        let mut stack_state =
            alien_core::StackState::with_resource_prefix(Platform::Kubernetes, "e2e123".into());
        stack_state.resources.insert(
            "assets".to_string(),
            StackResourceState::new_pending(
                Storage::RESOURCE_TYPE.to_string(),
                Resource::new(Storage::new("assets".to_string()).build()),
                Some(ResourceLifecycle::Frozen),
                Vec::new(),
            )
            .with_updates(|state| {
                state.status = ResourceStatus::Running;
                state.outputs = Some(ResourceOutputs::new(alien_core::StorageOutputs {
                    bucket_name: "e2e123-assets".to_string(),
                }));
            }),
        );
        let values = render_manager_fetch_values(ManagerFetchHelmValuesOptions {
            deployment_id: "dep_123",
            deployment_name: "deployment",
            manager_url: "https://management.example.com",
            runtime_encryption_key: "",
            credential: ManagementCredential::Token("token"),
            stack: &sample_stack(),
            stack_state: &stack_state,
            stack_settings: &StackSettings::default(),
            base_platform: Some(Platform::Aws),
            region: Some("us-east-1"),
            gcp_project_id: None,
            azure_location: None,
        })
        .unwrap();
        let values: YamlValue = serde_yaml::from_str(&values).unwrap();
        let binding = yaml_path(&values, &["infrastructure", "assets"]).expect("assets binding");
        assert_eq!(binding["type"].as_str(), Some("storage"));
        assert_eq!(binding["service"].as_str(), Some("s3"));
        assert_eq!(binding["bucketName"].as_str(), Some("e2e123-assets"));
        // The queue has no created resource to bind: it stays unbound.
        assert!(yaml_path(&values, &["infrastructure", "jobs"]).is_none());
    }

    #[test]
    fn registered_setup_values_leave_the_key_empty_for_the_operator_to_create() {
        let values = setup_values_with_key("").unwrap();
        assert_eq!(
            yaml_path(
                &serde_yaml::from_str::<YamlValue>(&values).unwrap(),
                &["runtime", "encryption", "key"]
            )
            .and_then(YamlValue::as_str),
            Some("")
        );
    }

    #[test]
    fn registered_setup_values_reject_invalid_runtime_encryption_key() {
        let error =
            setup_values_with_key("replace-me-with-a-stable-64-character-encryption-secret")
                .unwrap_err();
        assert!(error.to_string().contains("64 hex characters"), "{error}");
    }

    #[test]
    fn registered_setup_values_scope_the_collector_to_the_prefix() {
        let values = setup_values_with_key("").unwrap();

        let values_yaml: YamlValue =
            serde_yaml::from_str(&values).expect("registered setup values should parse");
        assert_eq!(
            yaml_path(
                &values_yaml,
                &["logCollector", "scope", "deploymentLabelValue"]
            )
            .and_then(YamlValue::as_str),
            Some("e2e123")
        );
    }

    #[test]
    fn registered_setup_values_enable_eks_cluster_bootstrap_from_registered_config() {
        let cluster = KubernetesCluster::new("kubernetes".to_string())
            .provider(KubernetesClusterProvider::Eks)
            .ownership(KubernetesClusterOwnership::Managed)
            .namespace("alien-test".to_string())
            .heartbeat_mode(alien_core::KubernetesHeartbeatMode::KubernetesApiAndCloudMetadata)
            .build();
        let stack = Stack::new("sample-stack".to_string())
            .add(cluster.clone(), ResourceLifecycle::Frozen)
            .build();
        let mut stack_state =
            alien_core::StackState::with_resource_prefix(Platform::Kubernetes, "e2e123".into());
        stack_state.resources.insert(
            "kubernetes".to_string(),
            StackResourceState::new_pending(
                KubernetesCluster::RESOURCE_TYPE.to_string(),
                Resource::new(cluster),
                Some(ResourceLifecycle::Frozen),
                Vec::new(),
            ),
        );

        let values = render_manager_fetch_values(ManagerFetchHelmValuesOptions {
            deployment_id: "dep_123",
            deployment_name: "deployment",
            manager_url: "https://management.example.com",
            runtime_encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            credential: ManagementCredential::Token("token"),
            stack: &stack,
            stack_state: &stack_state,
            stack_settings: &StackSettings::default(),
            base_platform: Some(Platform::Aws),
            region: Some("us-east-1"),
            gcp_project_id: None,
            azure_location: None,
        })
        .expect("registered setup values should render");

        assert!(values.contains("clusterBootstrap:"));
        assert!(values
            .contains("storageClass:\n    default:\n      enabled: true\n      name: \"gp3\""));
        assert!(values.contains("ingress:\n    eksAutoMode:\n      enabled: true\n      name: alb"));
        assert!(values
            .contains("compute:\n    eksAutoMode:\n      arm64NodePool:\n        enabled: true"));
    }

    #[test]
    fn registered_setup_values_use_azure_workload_identity_client_id() {
        let mut stack_state =
            alien_core::StackState::with_resource_prefix(Platform::Kubernetes, "e2e123".into());
        let rsm = RemoteStackManagement::new("management".to_string()).build();
        stack_state.resources.insert(
            "management".to_string(),
            StackResourceState::new_pending(
                RemoteStackManagement::RESOURCE_TYPE.to_string(),
                Resource::new(rsm),
                Some(ResourceLifecycle::Frozen),
                Vec::new(),
            )
            .with_updates(|state| {
                state.status = ResourceStatus::Running;
                state.outputs = Some(ResourceOutputs::new(RemoteStackManagementOutputs {
                    management_resource_id: "/subscriptions/sub/resourceGroups/rg/providers/Microsoft.ManagedIdentity/userAssignedIdentities/manager".to_string(),
                    access_configuration: serde_json::json!({
                        "uamiClientId": "11111111-2222-3333-4444-555555555555",
                        "tenantId": "tenant"
                    })
                    .to_string(),
                    legacy_remote_bindings_access: None,
                }));
            }),
        );

        let values = render_manager_fetch_values(ManagerFetchHelmValuesOptions {
            deployment_id: "dep_123",
            deployment_name: "deployment",
            manager_url: "https://management.example.com",
            runtime_encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            credential: ManagementCredential::Token("token"),
            stack: &sample_stack(),
            stack_state: &stack_state,
            stack_settings: &StackSettings::default(),
            base_platform: Some(Platform::Azure),
            region: Some("eastus"),
            gcp_project_id: None,
            azure_location: Some("eastus"),
        })
        .expect("registered setup values should render");

        assert!(values.contains(
            "'azure.workload.identity/client-id': '11111111-2222-3333-4444-555555555555'"
        ));
        assert!(!values.contains("'azure.workload.identity/client-id': '/subscriptions/sub"));
        assert!(values.contains("azure.workload.identity/use: 'true'"));
        assert!(values.contains("subscriptionId: 'sub'"));
        assert!(values.contains("tenantId: 'tenant'"));
    }

    #[test]
    fn registered_setup_values_include_azure_agc_cluster_bootstrap() {
        let mut stack_state =
            alien_core::StackState::with_resource_prefix(Platform::Kubernetes, "e2e123".into());
        let cluster = KubernetesCluster::new("kubernetes".to_string())
            .provider(KubernetesClusterProvider::Aks)
            .ownership(KubernetesClusterOwnership::Managed)
            .namespace("alien-test".to_string())
            .heartbeat_mode(alien_core::KubernetesHeartbeatMode::KubernetesApiAndCloudMetadata)
            .build();
        stack_state.resources.insert(
            "kubernetes".to_string(),
            StackResourceState::new_pending(
                KubernetesCluster::RESOURCE_TYPE.to_string(),
                Resource::new(cluster),
                Some(ResourceLifecycle::Frozen),
                Vec::new(),
            )
            .with_updates(|state| {
                state.status = ResourceStatus::Running;
                state.outputs = Some(ResourceOutputs::new(KubernetesClusterOutputs {
                    provider: KubernetesClusterProvider::Aks,
                    ownership: KubernetesClusterOwnership::Managed,
                    namespace: "alien-test".to_string(),
                    cluster_name: Some("e2e-k8s".to_string()),
                    cluster_id: Some("e2e-k8s".to_string()),
                    kubernetes_api_reachable: true,
                    namespace_ready: true,
                    rbac_ready: true,
                    operator_ready: false,
                    cloud_metadata_ready: Some(true),
                    azure_application_gateway_for_containers: Some(
                        AzureApplicationGatewayForContainersBootstrap {
                            alb_name: "e2e-alb".to_string(),
                            alb_namespace: "alien-test".to_string(),
                            association_subnet_id: "/subscriptions/sub/resourceGroups/rg/providers/Microsoft.Network/virtualNetworks/vnet/subnets/alb".to_string(),
                        },
                    ),
                    version: None,
                    status_message: None,
                }));
            }),
        );

        let values = render_manager_fetch_values(ManagerFetchHelmValuesOptions {
            deployment_id: "dep_123",
            deployment_name: "deployment",
            manager_url: "https://management.example.com",
            runtime_encryption_key: TEST_RUNTIME_ENCRYPTION_KEY,
            credential: ManagementCredential::Token("token"),
            stack: &sample_stack(),
            stack_state: &stack_state,
            stack_settings: &StackSettings::default(),
            base_platform: Some(Platform::Azure),
            region: Some("eastus"),
            gcp_project_id: None,
            azure_location: Some("eastus"),
        })
        .expect("registered setup values should render");

        assert!(values.contains("azureApplicationGatewayForContainers:"));
        assert!(values.contains("enabled: true"));
        assert!(values.contains("name: 'e2e-alb'"));
        assert!(values.contains("namespace: 'alien-test'"));
        assert!(values.contains(
            "associationSubnetId: '/subscriptions/sub/resourceGroups/rg/providers/Microsoft.Network/virtualNetworks/vnet/subnets/alb'"
        ));
    }

    #[test]
    fn fullname_defaults_to_release_name() {
        let helpers = helpers_tpl();

        assert!(helpers.contains("{{- .Release.Name | trunc 63 | trimSuffix \"-\" -}}"));
        assert!(!helpers.contains("printf \"%s-%s\" .Release.Name"));
    }
}
