//! Separate shared environment secrets from customer-written deployer slots.

use crate::error::{ErrorData, Result};
use crate::mutations::runs_on_platform_or_base;
use crate::StackMutation;
use alien_core::permissions::{PermissionProfile, PermissionSet, PermissionSetReference};
use alien_core::vault_naming;
use alien_core::{
    ComputeCluster, ComputeKind, Container, Daemon, DeploymentConfig, ExposeProtocol, Platform,
    Postgres, RemoteStackManagement, ResourceEntry, ResourceLifecycle, ResourceRef, SecretDelivery,
    ServiceAccount, Stack, StackState, Vault, Worker, DEPLOYER_SECRETS_VAULT_ID,
};
use alien_error::{AlienError, Context, IntoAlienError};
use async_trait::async_trait;
use std::collections::{BTreeMap, BTreeSet};
use tracing::{debug, info};

use alien_core::{machine_secrets_installed, MACHINE_WORKLOAD_SECRETS_READ_ID};

/// Adds the shared vault for Worker environment secrets and Azure infrastructure secrets.
/// Management keeps read/write access to the values it supplies here.
pub struct SecretsVaultMutation;

/// Resource id this mutation reserves for the deployment secrets vault.
///
/// Owned by `alien_core::gateability` so the gating rules the generators
/// enforce agree with this mutation on one constant; re-exported here for the
/// preflight callers that always read it from this module.
pub use alien_core::SECRETS_VAULT_ID;

#[async_trait]
impl StackMutation for SecretsVaultMutation {
    fn description(&self) -> &'static str {
        "Add secrets vault for environment variable storage"
    }

    fn should_run(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> bool {
        if stack_state.platform == Platform::Machines {
            return stack.resources.contains_key(SECRETS_VAULT_ID)
                || config.external_bindings.has(SECRETS_VAULT_ID);
        }

        let explicitly_configured = stack.resources.contains_key(SECRETS_VAULT_ID)
            || config.external_bindings.has(SECRETS_VAULT_ID);
        // The role that reads host daemons' secrets belongs to this vault. Only a setup
        // package's emitters create it, and a package is prepared against an empty state
        // outside a setup run; a direct setup creates no such role, so it doesn't take the
        // vault for it.
        let new_host_daemon_reader = stack_state.platform == Platform::Aws
            && alien_core::needs_daemon_secrets_reader(stack)
            && stack_state.resources.is_empty()
            && !config.setup_run;
        // An installed AWS vault stays through every release: it is Frozen, and an install may
        // hold it for the host daemons' reader alone. A setup rerun keeps it for that reader
        // while a host daemon remains.
        let installed_on_aws = stack_state.platform == Platform::Aws
            && stack_state.resources.contains_key(SECRETS_VAULT_ID)
            && (!config.setup_run || alien_core::needs_daemon_secrets_reader(stack));

        explicitly_configured
            || new_host_daemon_reader
            || installed_on_aws
            || vault_needed_besides_daemon_reader(stack, stack_state, config)
    }

    async fn mutate(
        &self,
        mut stack: Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<Stack> {
        info!("Adding deployment secrets vault and scoped runtime access");

        let secrets_vault_id = SECRETS_VAULT_ID;

        let infrastructure_only = azure_setup_needs_vault(&stack, stack_state, config)
            && !config.external_bindings.has(SECRETS_VAULT_ID)
            && !stack.resources.values().any(|entry| {
                entry.config.resource_type() == Worker::RESOURCE_TYPE
                    && (!SecretDelivery::resolve(stack_state.platform, ComputeKind::Worker)
                        .is_native_projection()
                        || config.monitoring.is_some())
            });

        // Step 1: Add vault resource if it doesn't already exist
        if !stack.resources.contains_key(secrets_vault_id) {
            let vault = Vault::new(secrets_vault_id.to_string()).build();
            let vault_entry = ResourceEntry {
                enabled_when: None,
                config: alien_core::Resource::new(vault),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                // This locator is synchronized for the manager's internal secret-delivery path.
                // It does not expose the vault through the Remote Bindings API.
                display_name: Some("Application secrets".to_string()),
                description: Some("Stores secrets delivered to application workloads.".to_string()),
                remote_access: false,
            };
            stack
                .resources
                .insert(secrets_vault_id.to_string(), vault_entry);
            debug!("Added secrets vault resource");
        } else {
            debug!("Secrets vault already exists");
        }

        // Native-projected Workers need the vault only when their wrapper has
        // runtime-owned monitoring credentials. Other Worker hosts consume the
        // vault-backed app-secret pointer regardless of monitoring.
        let worker_vault_access_required =
            !SecretDelivery::resolve(stack_state.platform, ComputeKind::Worker)
                .is_native_projection()
                || config.monitoring.is_some();
        if worker_vault_access_required {
            link_vault_to_worker_runtimes(&mut stack, secrets_vault_id)?;
            let worker_profiles = compute_profiles(&stack, |entry| {
                entry
                    .config
                    .downcast_ref::<Worker>()
                    .map(|w| &w.permissions)
            });
            add_vault_read_permissions_to_profiles(&mut stack, secrets_vault_id, worker_profiles);
        }
        add_vault_dependency_to_compute_clusters(
            &mut stack,
            secrets_vault_id,
            stack_state.platform,
        );

        // Step 4: Add vault data permissions to management profile for the secrets vault.
        // This allows the control plane to sync secret environment variables without
        // granting access to user-declared vaults. Automatic AWS setup installs the
        // stack-wide vault grant with the management role;
        // see ManagementPermissionProfileMutation. A vault-scoped grant would make the
        // runtime write a policy onto its own management role, which is denied.
        //
        // On AWS, GCP and Azure management only writes here: environment sync, the AWS sandbox
        // egress key and the gateway configuration are write-only, so the vendor-side identity
        // cannot read the deployment's secrets back. Azure refuses internet sandboxes at plan time
        // (`SandboxPlatformSupportCheck`), and GCP's `internet` is Google's own open outbound
        // path with no gateway, so no controller there reads this vault.
        // Kubernetes keeps the read: its gateway controllers read the configuration back.
        if !(stack_state.platform == Platform::Aws
            && config.stack_settings.setup_management == alien_core::SetupManagement::Automatic)
        {
            let needs_certificates = runs_on_platform_or_base(stack_state, config, Platform::Azure)
                && stack.resources.values().any(|entry| {
                    (entry.config.downcast_ref::<Container>().is_some()
                        || entry.config.downcast_ref::<Daemon>().is_some())
                        && azure_resource_needs_vault(entry)
                });
            let write_only = matches!(
                stack_state.platform,
                Platform::Aws | Platform::Gcp | Platform::Azure
            );
            add_vault_permissions_to_management(
                &mut stack,
                secrets_vault_id,
                !infrastructure_only && !write_only,
                needs_certificates,
            )?;
        }

        if machine_secrets_opted_in(stack_state, config) {
            add_machine_workload_secret_read(&mut stack, secrets_vault_id)?;
        }

        match stack_state.platform {
            Platform::Aws => {
                super::sandbox_gateway_permissions::configure_aws_gateway_permissions(&mut stack)?
            }
            Platform::Kubernetes => {
                super::sandbox_gateway_permissions::configure_kubernetes_gateway_permissions(
                    &mut stack,
                )?
            }
            Platform::Gcp => {
                super::sandbox_gateway_permissions::configure_gcp_gateway_permissions(&mut stack)?
            }
            _ => {}
        }

        Ok(stack)
    }
}

/// The deployer secret slots of `config`'s deployment. A protected install reads every one from
/// the vault: the verifier's list for a worker comes from the signed stack alone, so setup
/// links and grants the same slots.
fn deployer_slots<'a>(
    inputs: &'a [alien_core::StackInputDefinition],
    config: &DeploymentConfig,
    platform: Platform,
) -> Vec<alien_core::DeployerSecretSlot<'a>> {
    if config.stack_settings.signing.is_some() {
        return alien_core::protected_deployer_secret_slots(inputs, &config.input_values, platform);
    }
    alien_core::deployer_secret_slots(
        inputs,
        &config.input_values,
        config.stored_secret_input_ids.as_deref(),
        &config.environment_variables.variables,
        platform,
    )
}

/// Adds the setup-owned vault for customer-written deployer secret slots.
pub struct DeployerSecretsVaultMutation;

#[async_trait]
impl StackMutation for DeployerSecretsVaultMutation {
    fn description(&self) -> &'static str {
        "Add the deployer secrets vault and scoped workload access"
    }

    fn should_run(&self, stack: &Stack, state: &StackState, config: &DeploymentConfig) -> bool {
        state.resources.contains_key(DEPLOYER_SECRETS_VAULT_ID)
            || deployer_slots(&stack.inputs, config, state.platform)
                .iter()
                .any(|slot| !slot.has_stored_value)
            || (state.platform == Platform::Aws
                && stack
                    .permissions
                    .profiles
                    .values()
                    .any(has_stack_wide_vault_grant))
    }

    async fn mutate(
        &self,
        mut stack: Stack,
        state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<Stack> {
        let has_native_slots = deployer_slots(&stack.inputs, config, state.platform)
            .iter()
            .any(|slot| !slot.has_stored_value);
        let installed_vault = state.resources.contains_key(DEPLOYER_SECRETS_VAULT_ID);
        if !has_native_slots && !installed_vault {
            if state.platform == Platform::Aws {
                // Install future-slot protection even before the first native
                // input is declared, without creating an unnecessary vault.
                protect_unmapped_deployer_secrets(&mut stack, &BTreeMap::new())?;
            }
            return Ok(stack);
        }
        validate_workload_vault_grants(&stack)?;
        let keys = if [Platform::Aws, Platform::Gcp, Platform::Azure]
            .into_iter()
            .any(|platform| runs_on_platform_or_base(state, config, platform))
        {
            let mut keys = deployer_secret_keys_by_profile(&stack, config, state.platform)?;
            if installed_vault {
                // Setup packages declare slot access before stored input values are known.
                // Delivery can change without changing the IAM policy setup installed.
                // Retain only an exact canonical grant for this profile's current mappings;
                // new or remapped slots still go through ordinary compatibility checks.
                for (profile, declared_keys) in
                    declared_deployer_secret_grant_candidates(&stack, state.platform)
                {
                    let installed = state
                        .resources
                        .get(&format!("{profile}-sa"))
                        .filter(|resource| resource.lifecycle == Some(ResourceLifecycle::Frozen))
                        .and_then(|resource| resource.config.downcast_ref::<ServiceAccount>())
                        .and_then(|account| {
                            account
                                .resource_permission_sets
                                .get(DEPLOYER_SECRETS_VAULT_ID)
                        });
                    let declared = deployer_secrets_read_permission_set(&declared_keys)?;
                    if installed.is_some_and(|grants| grants.contains(&declared)) {
                        keys.insert(profile, declared_keys);
                    }
                }
            }
            keys
        } else {
            BTreeMap::new()
        };
        stack.resources.insert(
            DEPLOYER_SECRETS_VAULT_ID.to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(
                    Vault::new(DEPLOYER_SECRETS_VAULT_ID.to_string()).build(),
                ),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: Some("Deployer secrets".to_string()),
                description: Some(
                    "Stores secret input values supplied by the installer.".to_string(),
                ),
                remote_access: false,
                enabled_when: None,
            },
        );
        if matches!(
            state.platform,
            Platform::Aws | Platform::Gcp | Platform::Azure
        ) {
            if state.platform == Platform::Aws {
                protect_unmapped_deployer_secrets(&mut stack, &keys)?;
            }
            add_deployer_secret_read_permissions(&mut stack, DEPLOYER_SECRETS_VAULT_ID, keys)?;
        }
        if !SecretDelivery::resolve(state.platform, ComputeKind::Worker).is_native_projection() {
            let slots = deployer_slots(&stack.inputs, config, state.platform);
            for (id, entry) in &mut stack.resources {
                if let Some(worker) = entry.config.downcast_mut::<Worker>() {
                    if slots.iter().any(|slot| {
                        !slot.has_stored_value
                            && slot.input.env.iter().any(|mapping| mapping.targets(id))
                    }) {
                        let vault_ref =
                            ResourceRef::new(Vault::RESOURCE_TYPE, DEPLOYER_SECRETS_VAULT_ID);
                        if !worker.links.contains(&vault_ref) {
                            worker.links.push(vault_ref);
                        }
                    }
                }
            }
        }
        Ok(stack)
    }
}

/// Ordinary vault grants must not widen the slot grants installed below.
fn validate_workload_vault_grants(stack: &Stack) -> Result<()> {
    for (profile_name, profile) in &stack.permissions.profiles {
        for (scope, permissions) in &profile.0 {
            let normalized_scope = scope.replace('_', "-").to_ascii_lowercase();
            let overlaps = normalized_scope == DEPLOYER_SECRETS_VAULT_ID
                || DEPLOYER_SECRETS_VAULT_ID.starts_with(&format!("{normalized_scope}-"));
            if !overlaps {
                continue;
            }
            for permission in permissions {
                let canonical = match permission {
                    PermissionSetReference::Name(name) => {
                        alien_permissions::get_permission_set(name)
                            .map(|set| set.id.as_str())
                            .unwrap_or(name.as_str())
                    }
                    PermissionSetReference::Inline(set) => set.id.as_str(),
                };
                if matches!(
                    canonical,
                    "vault/data-read" | "vault/data-write" | "vault/provision"
                ) {
                    return Err(AlienError::new(ErrorData::StackMutationFailed {
                        mutation_name: "DeployerSecretsVaultMutation".to_string(),
                        message: format!("Workload profile '{profile_name}' grants '{canonical}' on '{scope}', which overlaps deployer secrets. Scope ordinary vault access to a separate vault; deployer slot access comes from input mappings."),
                        resource_id: Some(DEPLOYER_SECRETS_VAULT_ID.to_string()),
                    }));
                }
            }
        }
    }
    Ok(())
}

fn has_stack_wide_vault_grant(profile: &PermissionProfile) -> bool {
    profile.0.get("*").is_some_and(|permissions| {
        permissions.iter().any(|permission| {
            let canonical = match permission {
                PermissionSetReference::Name(name) => alien_permissions::get_permission_set(name)
                    .map(|set| set.id.as_str())
                    .unwrap_or(name.as_str()),
                PermissionSetReference::Inline(set) => set.id.as_str(),
            };
            matches!(
                canonical,
                "vault/data-read" | "vault/data-write" | "vault/provision"
            )
        })
    })
}

/// Stack-wide AWS vault grants remain useful for ordinary application vaults.
/// Explicit denies keep those grants from exposing another workload's slots.
fn protect_unmapped_deployer_secrets(
    stack: &mut Stack,
    keys_by_profile: &BTreeMap<String, BTreeSet<String>>,
) -> Result<()> {
    // Include stored inputs too: a leftover native key must not become readable
    // merely because its current delivery uses a stored value.
    let all_keys: BTreeSet<_> = stack
        .inputs
        .iter()
        .filter(|input| alien_core::is_deployer_secret_input(input))
        .map(|input| alien_core::deployer_secret_vault_key(&input.id))
        .collect();
    for (name, profile) in &mut stack.permissions.profiles {
        if !has_stack_wide_vault_grant(profile) {
            continue;
        }
        let denied: Vec<_> = all_keys.iter()
            .filter(|key| !keys_by_profile.get(name).is_some_and(|keys| keys.contains(*key)))
            .map(|key| format!("arn:aws:ssm:${{awsRegion}}:${{awsAccountId}}:parameter/${{stackPrefix}}-{DEPLOYER_SECRETS_VAULT_ID}-{key}"))
            .collect();
        let prefix = format!("arn:aws:ssm:${{awsRegion}}:${{awsAccountId}}:parameter/${{stackPrefix}}-{DEPLOYER_SECRETS_VAULT_ID}-*");
        let root_path = "arn:aws:ssm:${awsRegion}:${awsAccountId}:parameter/";
        let mut aws = vec![
            serde_json::json!({
                // Workloads never write customer slots, including slots introduced
                // by a later release that are not in the current input definitions.
                "effect": "Deny",
                "grant": { "actions": ["ssm:PutParameter", "ssm:DeleteParameter*", "ssm:LabelParameterVersion", "ssm:UnlabelParameterVersion", "ssm:AddTagsToResource", "ssm:RemoveTagsFromResource", "ssm:PutResourcePolicy", "ssm:DeleteResourcePolicy"] },
                "binding": { "stack": { "resources": [prefix] }, "resource": { "resources": [prefix] } }
            }),
            serde_json::json!({
                // Path queries authorize the requested path, not returned keys.
                // Slots have no slash, so only the root path can include them.
                "effect": "Deny", "grant": { "actions": ["ssm:GetParametersByPath"] },
                "binding": { "stack": { "resources": [root_path] }, "resource": { "resources": [root_path] } }
            }),
        ];
        if !denied.is_empty() {
            aws.push(serde_json::json!({
                "effect": "Deny", "grant": { "actions": ["ssm:GetParameter*"] },
                "binding": { "stack": { "resources": denied }, "resource": { "resources": denied } }
            }));
        }
        let guard: PermissionSet = serde_json::from_value(serde_json::json!({
            "id": "vault/protect-unmapped-deployer-secrets",
            "description": "Deny workload writes to customer slots and reads of unmapped declared slots",
            "platforms": { "aws": aws }
        })).into_alien_error().context(ErrorData::StackMutationFailed {
            mutation_name: "DeployerSecretsVaultMutation".to_string(),
            message: "Failed to build unmapped deployer secret protection".to_string(),
            resource_id: None,
        })?;
        let global = profile.0.entry("*".to_string()).or_default();
        global.retain(|permission| permission.id() != guard.id);
        global.push(PermissionSetReference::from_inline(guard));
    }
    Ok(())
}

/// Managed Azure database passwords need a setup vault even when workloads run
/// in Kubernetes. Kubernetes HTTP endpoints use their own ingress certificates.
fn azure_setup_needs_vault(stack: &Stack, state: &StackState, config: &DeploymentConfig) -> bool {
    runs_on_platform_or_base(state, config, Platform::Azure)
        && stack.resources.values().any(|entry| {
            if state.platform == Platform::Kubernetes {
                entry.lifecycle == ResourceLifecycle::Frozen
                    && entry.config.downcast_ref::<Postgres>().is_some()
            } else {
                azure_resource_needs_vault(entry)
            }
        })
}

/// Azure databases and HTTP endpoints store passwords or certificates in the shared vault.
/// TCP passthrough and private workloads do not need certificate storage.
pub(super) fn azure_resource_needs_vault(entry: &ResourceEntry) -> bool {
    if entry.config.downcast_ref::<Postgres>().is_some() {
        return true;
    }
    let endpoints = if let Some(container) = entry.config.downcast_ref::<Container>() {
        &container.public_endpoints
    } else if let Some(daemon) = entry.config.downcast_ref::<Daemon>() {
        &daemon.public_endpoints
    } else {
        return false;
    };
    endpoints
        .iter()
        .any(|endpoint| endpoint.protocol == ExposeProtocol::Http)
}

/// Compute-cluster machine identities receive narrowly scoped read access to the
/// deployment secrets vault. Make the Frozen vault an explicit dependency so
/// provider-specific ComputeCluster controllers never assign that access
/// against a vault whose outputs or cloud resource do not exist yet.
///
/// AWS Parameter Store vaults are namespaces rather than provisioned resources.
/// Their setup emitters only produce IAM policy attachments, so treating those
/// attachments as the vault dependency target creates a cycle between the
/// compute role, vault policies, and execution role. The compute role already
/// carries its scoped Parameter Store access and has no vault resource to await.
fn add_vault_dependency_to_compute_clusters(stack: &mut Stack, vault_id: &str, platform: Platform) {
    if matches!(platform, Platform::Aws | Platform::Kubernetes) {
        return;
    }

    let vault_ref = ResourceRef::new(Vault::RESOURCE_TYPE, vault_id);

    for (resource_id, entry) in &mut stack.resources {
        if entry.config.resource_type() != ComputeCluster::RESOURCE_TYPE {
            continue;
        }
        if entry
            .dependencies
            .iter()
            .any(|dependency| dependency == &vault_ref)
        {
            continue;
        }

        entry.dependencies.push(vault_ref.clone());
        debug!(
            compute_cluster = %resource_id,
            vault = %vault_id,
            "Made the compute cluster depend on its deployment secrets vault"
        );
    }
}

/// Link the secrets vault only to Worker wrappers selected by the caller.
fn link_vault_to_worker_runtimes(stack: &mut Stack, vault_id: &str) -> Result<()> {
    let vault_ref = ResourceRef::new(Vault::RESOURCE_TYPE, vault_id);
    let mut linked_count = 0;

    for (resource_id, entry) in &mut stack.resources {
        let resource_type = entry.config.resource_type();

        if resource_type != Worker::RESOURCE_TYPE {
            continue;
        }

        let Some(worker) = entry.config.downcast_mut::<Worker>() else {
            continue;
        };

        // Add vault link if not already present
        if !worker.links.iter().any(|link| link.id() == vault_id) {
            worker.links.push(vault_ref.clone());
            linked_count += 1;
            debug!("Linked secrets vault to compute resource '{}'", resource_id);
        }
    }

    if linked_count > 0 {
        info!("Linked secrets vault to {linked_count} Worker runtimes");
    }

    Ok(())
}

/// The distinct permission profiles of the resources `profile` selects.
fn compute_profiles(
    stack: &Stack,
    profile: impl Fn(&ResourceEntry) -> Option<&String>,
) -> BTreeSet<String> {
    stack
        .resources
        .values()
        .filter_map(profile)
        .cloned()
        .collect()
}

/// For each workload permission profile, the vault keys of the
/// deployer secret slots on `platform` that map into it.
///
/// Every workload that uses a profile runs with that profile's cloud identity,
/// so a profile can only read the secrets all of its workloads receive. Two
/// Workloads that share a profile but receive different deployer
/// secrets are refused rather than letting one read the other's.
fn deployer_secret_keys_by_profile(
    stack: &Stack,
    config: &DeploymentConfig,
    platform: Platform,
) -> Result<BTreeMap<String, BTreeSet<String>>> {
    // The same slots delivery reads: a secret the developer may also provide
    // and has a stored developer value is not a slot.
    let slots = deployer_slots(&stack.inputs, config, platform);
    if slots.is_empty() {
        return Ok(BTreeMap::new());
    }

    // profile -> (first workload seen with it, the keys that workload receives)
    let mut by_profile: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    for (resource_id, entry) in &stack.resources {
        let profile = if let Some(worker) = entry.config.downcast_ref::<Worker>() {
            Some(&worker.permissions)
        } else if let Some(container) = entry.config.downcast_ref::<Container>() {
            Some(&container.permissions)
        } else if let Some(daemon) = entry.config.downcast_ref::<Daemon>() {
            daemon.permissions.as_ref()
        } else {
            continue;
        };
        // Concrete pre-vault values retain their delivery until removed.
        // Presence IDs alone never stand in for such a value.
        let keys: BTreeSet<String> = slots
            .iter()
            .filter(|slot| !slot.has_stored_value)
            .filter(|slot| {
                slot.input
                    .env
                    .iter()
                    .any(|mapping| mapping.targets(resource_id))
            })
            .map(|slot| slot.vault_key.clone())
            .collect();
        let Some(profile) = profile else {
            if !keys.is_empty() {
                return Err(AlienError::new(ErrorData::ResourceValidationFailed {
                    resource_id: resource_id.clone(),
                    message: "A cloud daemon receiving deployer-vault secrets requires an explicit workload permission profile. Set permissions to a declared profile, or remove its deployer-secret mappings.".to_string(),
                }));
            }
            continue;
        };
        // Cloud-base Kubernetes keeps its existing secret projection and grant
        // behavior; only the missing workload identity is rejected here.
        if !matches!(platform, Platform::Aws | Platform::Gcp | Platform::Azure) {
            continue;
        }
        match by_profile.get(profile) {
            None => {
                by_profile.insert(profile.clone(), (resource_id.clone(), keys));
            }
            Some((other, other_keys)) if *other_keys != keys => {
                return Err(AlienError::new(ErrorData::ResourceValidationFailed {
                    resource_id: resource_id.clone(),
                    message: format!(
                        "'{resource_id}' and '{other}' share permission profile '{profile}' \
                         but receive different deployer secrets. Workloads that share a \
                         profile share one cloud identity, so either could read the other's \
                         secrets: give them separate permission profiles, or map the same \
                         deployer secrets into both."
                    ),
                }));
            }
            Some(_) => {}
        }
    }

    Ok(by_profile
        .into_iter()
        .filter(|(_, (_, keys))| !keys.is_empty())
        .map(|(profile, (_, keys))| (profile, keys))
        .collect())
}

/// Candidate grants only: stored-only mappings need not satisfy vault delivery's
/// identity rules. A shared profile is a candidate only when all its workloads
/// have identical declared mappings; an exact installed grant must still match.
fn declared_deployer_secret_grant_candidates(
    stack: &Stack,
    platform: Platform,
) -> BTreeMap<String, BTreeSet<String>> {
    let slots = alien_core::deployer_secret_slots(
        &stack.inputs,
        &Default::default(),
        Some(&[]),
        &[],
        platform,
    );
    let mut candidates: BTreeMap<String, Option<BTreeSet<String>>> = BTreeMap::new();
    for (id, entry) in &stack.resources {
        let profile = if let Some(worker) = entry.config.downcast_ref::<Worker>() {
            Some(&worker.permissions)
        } else if let Some(container) = entry.config.downcast_ref::<Container>() {
            Some(&container.permissions)
        } else {
            entry
                .config
                .downcast_ref::<Daemon>()
                .and_then(|daemon| daemon.permissions.as_ref())
        };
        let Some(profile) = profile else { continue };
        let keys = slots
            .iter()
            .filter(|slot| slot.input.env.iter().any(|mapping| mapping.targets(id)))
            .map(|slot| slot.vault_key.clone())
            .collect();
        candidates
            .entry(profile.clone())
            .and_modify(|candidate| {
                if candidate.as_ref() != Some(&keys) {
                    *candidate = None;
                }
            })
            .or_insert(Some(keys));
    }
    candidates
        .into_iter()
        .filter_map(|(profile, keys)| {
            keys.filter(|keys| !keys.is_empty())
                .map(|keys| (profile, keys))
        })
        .collect()
}

/// Id of the inline permission set that reads a profile's deployer secret slots.
const DEPLOYER_SECRETS_READ_ID: &str = "vault/deployer-secrets-read";

/// Lets each profile read exactly its deployer secret slots in `vault_name`.
fn add_deployer_secret_read_permissions(
    stack: &mut Stack,
    vault_name: &str,
    keys_by_profile: BTreeMap<String, BTreeSet<String>>,
) -> Result<()> {
    for (profile_name, keys) in keys_by_profile {
        let Some(profile) = stack.permissions.profiles.get_mut(&profile_name) else {
            // PermissionProfilesExistCheck reports a missing profile.
            debug!(
                "Skipping deployer secret read for nonexistent profile '{}'",
                profile_name
            );
            continue;
        };
        let vault_permissions = profile.0.entry(vault_name.to_string()).or_default();
        vault_permissions.retain(|set| set.id() != DEPLOYER_SECRETS_READ_ID);
        vault_permissions.push(PermissionSetReference::from_inline(
            deployer_secrets_read_permission_set(&keys)?,
        ));
        debug!(
            "Profile '{}' may read {} deployer secret slot(s) in vault '{}'",
            profile_name,
            keys.len(),
            vault_name
        );
    }
    Ok(())
}

/// Read access to these `deployer-secrets` vault keys, with `${resourceName}`
/// standing for the vault (its prefix on AWS and GCP, its name on Azure).
fn deployer_secrets_read_permission_set(keys: &BTreeSet<String>) -> Result<PermissionSet> {
    const VAULT: &str = "${resourceName}";

    let aws_parameters: Vec<String> = keys
        .iter()
        .map(|key| {
            format!(
                "arn:aws:ssm:${{awsRegion}}:${{awsAccountId}}:parameter/{}",
                vault_naming::parameter_store_parameter_name(VAULT, key)
            )
        })
        .collect();
    let gcp_condition = keys
        .iter()
        .map(|key| {
            let secret = format!(
                "projects/${{projectNumber}}/secrets/{}",
                vault_naming::secret_manager_secret_id(VAULT, key)
            );
            format!("resource.name == \"{secret}\" || resource.name.startsWith(\"{secret}/\")")
        })
        .collect::<Vec<_>>()
        .join(" || ");
    // Azure cannot assign per-secret RBAC before the customer creates a secret.
    // Only workloads with mapped slots receive read access to this dedicated vault.
    let azure = serde_json::json!([{
        "grant": { "predefinedRoles": ["Key Vault Secrets User"] },
        "binding": { "resource": { "scope": format!(
            "/subscriptions/${{subscriptionId}}/resourceGroups/${{resourceGroup}}/providers/Microsoft.KeyVault/vaults/{VAULT}"
        ) } }
    }]);

    serde_json::from_value(serde_json::json!({
        "id": DEPLOYER_SECRETS_READ_ID,
        "description": "Reads the deployer secrets mapped into this workload",
        "platforms": {
            "aws": [{
                "grant": { "actions": ["ssm:GetParameter"] },
                "binding": { "resource": { "resources": aws_parameters } }
            }],
            "gcp": [{
                "grant": { "predefinedRoles": ["roles/secretmanager.secretAccessor"] },
                "binding": { "resource": {
                    "scope": "projects/${projectName}",
                    "condition": {
                        "title": "DeployerSecretsRead",
                        "expression": gcp_condition
                    }
                } }
            }],
            "azure": azure
        }
    }))
    .into_alien_error()
    .context(ErrorData::StackMutationFailed {
        mutation_name: "SecretsVaultMutation".to_string(),
        message: "Failed to build the deployer secrets read permission set".to_string(),
        resource_id: None,
    })
}

/// New AWS installs, runs with setup authority, and installs whose profiles
/// already carry the machine workload grant take the machine workload vault
/// grants. An installed stack without the grant keeps its current secret path
/// on ordinary releases, so they never need setup; re-running setup opts it in.
/// Having the secrets vault is not a signal: a worker gives an install the
/// vault without the grant, and adding the grant to its frozen profile would
/// block the release.
fn machine_secrets_opted_in(stack_state: &StackState, config: &DeploymentConfig) -> bool {
    stack_state.platform == Platform::Aws
        && (stack_state.resources.is_empty()
            || config.setup_run
            || machine_secrets_installed(stack_state))
}

/// Whether an AWS setup package, prepared as `stack` with `stack_state` and `config`, has the
/// secrets vault only for the role that reads host daemons' secrets. A prepared stack that needs
/// the reader holds the vault, and the vault's id is reserved, so the vault being in `stack`
/// does not count as a reason.
pub fn secrets_vault_only_for_daemon_reader(
    stack: &Stack,
    stack_state: &StackState,
    config: &DeploymentConfig,
) -> bool {
    alien_core::needs_daemon_secrets_reader(stack)
        && !config.external_bindings.has(SECRETS_VAULT_ID)
        && !vault_needed_besides_daemon_reader(stack, stack_state, config)
}

/// Every reason for the vault other than a vault already in the stack, bound externally or
/// installed on AWS, and the host daemons' reader role.
fn vault_needed_besides_daemon_reader(
    stack: &Stack,
    stack_state: &StackState,
    config: &DeploymentConfig,
) -> bool {
    // Containers and daemons on AWS machines receive their secret values
    // through this vault rather than through the machine control plane.
    // Only new installs opt in: adding the vault and read grants to an
    // installed stack would make ordinary releases require setup. Installed
    // stacks keep their current secret path until setup is re-run.
    let machine_workloads = machine_secrets_opted_in(stack_state, config)
        && !machine_workload_profiles(stack).is_empty();
    let worker_needs_vault = stack.resources.values().any(|entry| {
        entry.config.resource_type() == Worker::RESOURCE_TYPE
            && (!SecretDelivery::resolve(stack_state.platform, ComputeKind::Worker)
                .is_native_projection()
                || config.monitoring.is_some())
    });
    machine_workloads
        || alien_core::sandbox_egress::has_sandbox_gateway(stack)
        || worker_needs_vault
        || azure_setup_needs_vault(stack, stack_state, config)
}

/// Permission profiles of the containers and daemons that run on machines.
/// Empty when the stack has no compute cluster.
fn machine_workload_profiles(stack: &Stack) -> BTreeSet<String> {
    if !stack
        .resources
        .values()
        .any(|entry| entry.config.resource_type() == ComputeCluster::RESOURCE_TYPE)
    {
        return BTreeSet::new();
    }
    stack
        .resources
        .iter()
        // The sandbox gateway reads its own config entry with a dedicated profile.
        .filter(|(id, _)| id.as_str() != alien_core::sandbox_egress::SANDBOX_EGRESS_GATEWAY_ID)
        .map(|(_, entry)| entry)
        .filter_map(|entry| {
            entry
                .config
                .downcast_ref::<Container>()
                .map(|container| container.permissions.clone())
                .or_else(|| {
                    entry
                        .config
                        .downcast_ref::<Daemon>()
                        .and_then(|daemon| daemon.permissions.clone())
                })
        })
        .collect()
}

/// Whether a profile name may be part of a machine workload secret prefix:
/// letters, digits, `-` and `_` only. Anything else (notably `.`) could make one
/// profile's prefix fall inside another's.
pub fn is_machine_workload_profile_name(profile: &str) -> bool {
    !profile.is_empty()
        && profile
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub use alien_core::machine_workload_secret_prefix;

/// Let each machine workload profile read its own values from the secrets vault
/// and nothing else in it. The grant names the profile, so a workload cannot
/// read what was written for another profile, and the management identity (which
/// only writes) cannot be used to read them back.
fn add_machine_workload_secret_read(stack: &mut Stack, vault_name: &str) -> Result<()> {
    for profile in machine_workload_profiles(stack) {
        if !stack.permissions.profiles.contains_key(&profile) {
            continue;
        }
        // Only profile names made of letters, digits, `-` and `_` get a grant.
        // The prefix is `hz.<profile>.`, so a profile `web.admin` would sit
        // inside the grant for `web`. The control plane refuses such names when
        // it writes values, so nothing is lost.
        if !is_machine_workload_profile_name(&profile) {
            continue;
        }
        let parameter = format!(
            "arn:aws:ssm:${{awsRegion}}:${{awsAccountId}}:parameter/{}",
            vault_naming::parameter_store_parameter_name(
                "${resourceName}",
                &format!("{}*", machine_workload_secret_prefix(&profile))
            )
        );
        let set: PermissionSet = serde_json::from_value(serde_json::json!({
            "id": MACHINE_WORKLOAD_SECRETS_READ_ID,
            "description": "Reads the secret values handed to this workload profile's machines",
            "platforms": {
                "aws": [{
                    "grant": { "actions": ["ssm:GetParameter"] },
                    "binding": { "resource": { "resources": [parameter] } }
                }]
            }
        }))
        .into_alien_error()
        .context(ErrorData::StackMutationFailed {
            mutation_name: "SecretsVaultMutation".to_string(),
            message: "Failed to build the machine workload secrets read permission set".to_string(),
            resource_id: None,
        })?;
        let permissions = stack
            .permissions
            .profiles
            .get_mut(&profile)
            .expect("checked above")
            .0
            .entry(vault_name.to_string())
            .or_default();
        permissions.retain(|existing| existing.id() != MACHINE_WORKLOAD_SECRETS_READ_ID);
        permissions.push(PermissionSetReference::Inline(set));
    }
    Ok(())
}

/// Add vault/data-read on `vault_name` to each of `profile_names`.
fn add_vault_read_permissions_to_profiles(
    stack: &mut Stack,
    vault_name: &str,
    profile_names: BTreeSet<String>,
) {
    let vault_permission = PermissionSetReference::from_name("vault/data-read");

    for profile_name in profile_names {
        if let Some(profile) = stack.permissions.profiles.get_mut(&profile_name) {
            let vault_permissions = profile.0.entry(vault_name.to_string()).or_default();
            if !vault_permissions
                .iter()
                .any(|p| p.id() == "vault/data-read")
            {
                vault_permissions.push(vault_permission.clone());
                debug!(
                    "Added vault/data-read to profile '{}' for vault '{}'",
                    profile_name, vault_name
                );
            }
        } else {
            // Profile doesn't exist - PermissionProfilesExistCheck should have caught this
            // Don't create the profile (fail fast on configuration errors)
            debug!(
                "Skipping vault permission for nonexistent profile '{}' (validation issue)",
                profile_name
            );
        }
    }
}

/// Author explicit vault data permissions into the management profile for this vault.
/// The generator treats these like any other management grant; the preflight is
/// the permission author.
fn add_vault_permissions_to_management(
    stack: &mut Stack,
    vault_name: &str,
    needs_read: bool,
    needs_certificates: bool,
) -> Result<()> {
    use alien_core::permissions::ManagementPermissions;

    if !stack
        .resources
        .values()
        .any(|entry| entry.config.resource_type() == RemoteStackManagement::RESOURCE_TYPE)
    {
        debug!(
            vault_name = %vault_name,
            "Skipping concrete vault management permissions because remote stack management is not present"
        );
        return Ok(());
    }

    // Get current management permissions
    let current_management = stack.permissions.management.clone();

    match current_management {
        ManagementPermissions::Auto | ManagementPermissions::Extend(_) => {
            // For Auto or Extend, author data access on this concrete vault resource.
            // This will be merged with auto-generated permissions by ManagementPermissionProfileMutation
            let vault_read_permission = PermissionSetReference::from_name("vault/data-read");
            let vault_write_permission = PermissionSetReference::from_name("vault/data-write");

            let mut management_profile = match current_management {
                ManagementPermissions::Extend(profile) => profile,
                _ => PermissionProfile::new(),
            };

            let vault_permissions = management_profile
                .0
                .entry(vault_name.to_string())
                .or_default();
            if needs_certificates
                && !vault_permissions
                    .iter()
                    .any(|p| p.id() == "vault/certificate-management")
            {
                vault_permissions.push(PermissionSetReference::from_name(
                    "vault/certificate-management",
                ));
            }
            if needs_read
                && !vault_permissions
                    .iter()
                    .any(|p| p.id() == "vault/data-read")
            {
                vault_permissions.push(vault_read_permission);
                debug!(
                    vault_name = %vault_name,
                    "Added vault/data-read to management profile for concrete vault resource"
                );
            }
            if !vault_permissions
                .iter()
                .any(|p| p.id() == "vault/data-write")
            {
                vault_permissions.push(vault_write_permission);
                debug!(
                    vault_name = %vault_name,
                    "Added vault/data-write to management profile for concrete vault resource"
                );
            }
            stack.permissions.management = ManagementPermissions::Extend(management_profile);
        }
        ManagementPermissions::Override(_) => {
            // Don't modify override - user has full control.
            debug!("Skipping concrete vault management permissions - management permissions are overridden");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compatibility::{FrozenResourcesUnchangedCheck, PermissionProfilesUnchangedCheck};
    use crate::mutations::service_account::ServiceAccountMutation;
    use crate::StackCompatibilityCheck;
    use alien_core::permissions::{ManagementPermissions, PermissionsConfig};
    use alien_core::{
        Container, ContainerCode, EnvironmentVariablesSnapshot, ExternalBindings, Platform,
        ResourceEntry, ResourceLifecycle, ResourceSpec, StackInputDefinition,
        StackInputEnvironmentMapping, StackInputKind, StackInputProvider, StackResourceState,
        StackSettings, StackState, Worker, WorkerCode,
    };
    use indexmap::IndexMap;

    fn empty_env_snapshot() -> EnvironmentVariablesSnapshot {
        EnvironmentVariablesSnapshot {
            variables: Vec::new(),
            hash: String::new(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
        }
    }

    fn remote_stack_management_entry() -> ResourceEntry {
        ResourceEntry {
            config: alien_core::Resource::new(
                RemoteStackManagement::new("management".to_string()).build(),
            ),
            lifecycle: ResourceLifecycle::Frozen,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        }
    }

    fn compute_cluster_stack() -> Stack {
        Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources: IndexMap::from([(
                "compute".to_string(),
                ResourceEntry {
                    config: alien_core::Resource::new(
                        ComputeCluster::new("compute".to_string()).build(),
                    ),
                    lifecycle: ResourceLifecycle::Frozen,
                    dependencies: Vec::new(),
                    display_name: None,
                    description: None,
                    remote_access: false,
                    enabled_when: None,
                },
            )]),
            permissions: PermissionsConfig {
                profiles: IndexMap::new(),
                management: ManagementPermissions::Auto,
            },
            supported_platforms: None,
            inputs: vec![],
        }
    }

    #[tokio::test]
    async fn postgres_preflights_prepare_cloud_dependencies_without_secret_read_access() {
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let stack = Stack::new("database-only".to_string())
                .add(
                    Postgres::new("database".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .add(
                    RemoteStackManagement::new("remote-stack-management".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .build();
            let config = DeploymentConfig::builder()
                .stack_settings(StackSettings::default())
                .environment_variables(empty_env_snapshot())
                .allow_frozen_changes(false)
                .external_bindings(ExternalBindings::default())
                .build();
            let state = StackState::new(platform);
            let runner = crate::runner::PreflightRunner::new();
            let prepared = runner
                .apply_mutations(stack, &state, &config)
                .await
                .expect("prepare Postgres");
            let repeated = runner
                .apply_mutations(prepared.clone(), &state, &config)
                .await
                .expect("repeat preflights");
            for stack in [prepared, repeated] {
                let database = stack.resources.get("database").expect("database");
                assert!(database.dependencies.contains(&ResourceRef::new(
                    alien_core::Network::RESOURCE_TYPE,
                    "default-network"
                )));
                if platform == Platform::Azure {
                    assert!(stack.resources.contains_key("default-resource-group"));
                    assert!(stack.resources.contains_key("enable-keyvault"));
                    assert_eq!(
                        stack.resources.get("secrets").expect("vault").lifecycle,
                        ResourceLifecycle::Frozen
                    );
                    assert!(database
                        .dependencies
                        .contains(&ResourceRef::new(Vault::RESOURCE_TYPE, "secrets")));
                    assert!(database.dependencies.contains(&ResourceRef::new(
                        alien_core::ServiceActivation::RESOURCE_TYPE,
                        "enable-postgresql"
                    )));
                    let ManagementPermissions::Extend(profile) = &stack.permissions.management
                    else {
                        panic!("expected explicit management permissions")
                    };
                    let permissions = &profile.0;
                    let vault_permissions = permissions.get("secrets").expect("vault permissions");
                    assert!(vault_permissions
                        .iter()
                        .any(|p| p.id() == "vault/data-write"));
                    assert!(!vault_permissions
                        .iter()
                        .any(|p| p.id() == "vault/data-read"));
                } else {
                    assert!(!stack.resources.contains_key("secrets"));
                    if platform == Platform::Gcp {
                        for id in [
                            "enable-cloud-sql",
                            "enable-compute-engine",
                            "enable-secret-manager",
                        ] {
                            assert!(database.dependencies.contains(&ResourceRef::new(
                                alien_core::ServiceActivation::RESOURCE_TYPE,
                                id
                            )));
                        }
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn azure_http_endpoints_need_vault_but_tcp_and_private_workloads_do_not() {
        for protocol in [None, Some(ExposeProtocol::Tcp), Some(ExposeProtocol::Http)] {
            let endpoints = protocol
                .map(|protocol| {
                    vec![alien_core::PublicEndpoint {
                        name: "web".to_string(),
                        port: 8080,
                        protocol,
                        host_label: None,
                        wildcard_subdomains: false,
                    }]
                })
                .unwrap_or_default();
            let mut container = Container::new("api".to_string())
                .code(ContainerCode::Image {
                    image: "example.com/api:latest".to_string(),
                })
                .cpu(ResourceSpec {
                    min: "0.5".to_string(),
                    desired: "0.5".to_string(),
                })
                .memory(ResourceSpec {
                    min: "512Mi".to_string(),
                    desired: "512Mi".to_string(),
                })
                .permissions("execution".to_string())
                .build();
            container.public_endpoints = endpoints.clone();
            let mut daemon = Daemon::new("daemon".to_string())
                .code(alien_core::DaemonCode::Image {
                    image: "example.com/api:latest".to_string(),
                })
                .cpu(ResourceSpec {
                    min: "0.5".to_string(),
                    desired: "0.5".to_string(),
                })
                .memory(ResourceSpec {
                    min: "512Mi".to_string(),
                    desired: "512Mi".to_string(),
                })
                .permissions("execution".to_string())
                .build();
            daemon.public_endpoints = endpoints;
            let stack = Stack::new("endpoints".to_string())
                .add(container, ResourceLifecycle::Live)
                .add(daemon, ResourceLifecycle::Live)
                .add(
                    RemoteStackManagement::new("management".into()).build(),
                    ResourceLifecycle::Frozen,
                )
                .build();
            let config = DeploymentConfig::builder()
                .stack_settings(StackSettings::default())
                .environment_variables(empty_env_snapshot())
                .allow_frozen_changes(false)
                .external_bindings(ExternalBindings::default())
                .build();
            for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
                let state = StackState::new(platform);
                let needed = platform == Platform::Azure && protocol == Some(ExposeProtocol::Http);
                assert_eq!(
                    SecretsVaultMutation.should_run(&stack, &state, &config),
                    needed
                );
                if needed {
                    let prepared = SecretsVaultMutation
                        .mutate(stack.clone(), &state, &config)
                        .await
                        .expect("inject endpoint Vault");
                    assert_eq!(
                        prepared.resources["secrets"].lifecycle,
                        ResourceLifecycle::Frozen
                    );
                    let profile = prepared
                        .management()
                        .profile()
                        .expect("shared vault permissions");
                    let grant = profile.0["secrets"]
                        .iter()
                        .find(|grant| grant.id() == "vault/certificate-management")
                        .expect("scoped certificate management");
                    let set = grant
                        .resolve(|name| alien_permissions::get_permission_set(name).cloned())
                        .unwrap();
                    let context = alien_permissions::PermissionContext::new()
                        .with_subscription_id("subscription")
                        .with_resource_group("group")
                        .with_resource_name("shared-vault")
                        .with_principal_id("manager");
                    let plan =
                        alien_permissions::generators::AzureRuntimePermissionsGenerator::new()
                            .generate_grant_plan(
                                &set,
                                alien_permissions::BindingTarget::Resource,
                                &context,
                            )
                            .unwrap();
                    assert!(plan
                        .bindings
                        .iter()
                        .all(|binding| binding.scope.ends_with("/vaults/shared-vault")));
                    assert!(plan.custom_roles.iter().any(|role| role
                        .role_definition
                        .data_actions
                        .iter()
                        .any(|action| action
                            == "Microsoft.KeyVault/vaults/certificates/import/action")));
                    let wired = super::super::infrastructure_dependencies::InfrastructureDependenciesMutation.mutate(prepared, &state, &config).await.expect("wire dependencies");
                    for id in ["api", "daemon"] {
                        assert!(wired.resources[id]
                            .dependencies
                            .contains(&ResourceRef::new(Vault::RESOURCE_TYPE, "secrets")));
                    }
                    assert!(
                        wired.permissions.profiles.is_empty(),
                        "certificate storage must not grant workloads Vault data access"
                    );
                }
            }
        }
    }

    #[test]
    fn aws_compute_cluster_skips_namespace_only_vault_dependency() {
        let mut stack = compute_cluster_stack();

        add_vault_dependency_to_compute_clusters(&mut stack, "secrets", Platform::Aws);

        assert!(stack
            .resources
            .get("compute")
            .expect("compute cluster")
            .dependencies
            .is_empty());
    }

    #[test]
    fn compute_cluster_depends_on_provisioned_vault_exactly_once() {
        let mut stack = compute_cluster_stack();

        add_vault_dependency_to_compute_clusters(&mut stack, "secrets", Platform::Azure);
        add_vault_dependency_to_compute_clusters(&mut stack, "secrets", Platform::Azure);

        let dependencies = &stack
            .resources
            .get("compute")
            .expect("compute cluster")
            .dependencies;
        assert_eq!(
            dependencies,
            &[ResourceRef::new(Vault::RESOURCE_TYPE, "secrets")]
        );
    }

    #[tokio::test]
    async fn test_adds_secrets_vault_and_links_to_function() {
        let worker = Worker::new("test-worker".to_string())
            .code(WorkerCode::Image {
                image: "test:latest".to_string(),
            })
            .permissions("test-profile".to_string())
            .build();

        let mut resources = IndexMap::new();
        resources.insert(
            "test-worker".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(worker),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        resources.insert("management".to_string(), remote_stack_management_entry());

        let mut profiles = IndexMap::new();
        profiles.insert("test-profile".to_string(), PermissionProfile::new());

        let stack = Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources,
            permissions: PermissionsConfig {
                profiles,
                management: ManagementPermissions::Auto,
            },
            supported_platforms: None,
            inputs: vec![],
        };

        let stack_state = StackState::new(Platform::Aws);
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        let mutation = SecretsVaultMutation;
        let result_stack = mutation
            .mutate(stack.clone(), &stack_state, &config)
            .await
            .unwrap();

        // Check that secrets vault was added
        assert!(result_stack.resources.contains_key("secrets"));
        let vault_entry = result_stack.resources.get("secrets").unwrap();
        assert_eq!(vault_entry.lifecycle, ResourceLifecycle::Frozen);

        // Check that vault was linked to the worker
        let function_entry = result_stack.resources.get("test-worker").unwrap();
        let worker = function_entry.config.downcast_ref::<Worker>().unwrap();
        assert!(
            worker.links.iter().any(|link| link.id() == "secrets"),
            "Worker should be linked to secrets vault"
        );

        // Check that vault/data-read was added to worker profile
        let function_profile = result_stack
            .permissions
            .profiles
            .get("test-profile")
            .unwrap();
        let vault_permissions = function_profile.0.get("secrets").unwrap();
        assert!(vault_permissions
            .iter()
            .any(|p| p.id() == "vault/data-read"));

        // Kubernetes projects app secrets natively. Without runtime monitoring,
        // its Worker wrapper has no reason to access the vault.
        let kubernetes_stack = mutation
            .mutate(
                stack.clone(),
                &StackState::new(Platform::Kubernetes),
                &config,
            )
            .await
            .unwrap();
        let worker = kubernetes_stack
            .resources
            .get("test-worker")
            .unwrap()
            .config
            .downcast_ref::<Worker>()
            .unwrap();
        assert!(worker.links.iter().all(|link| link.id() != "secrets"));
        assert!(kubernetes_stack
            .permissions
            .profiles
            .get("test-profile")
            .unwrap()
            .0
            .get("secrets")
            .is_none());

        // Runtime monitoring adds a vault-backed ALIEN_RUNTIME_SECRETS pointer
        // for the Worker wrapper, so the link and read permission are required.
        let mut monitoring_config = config;
        monitoring_config.monitoring = Some(alien_core::OtlpConfig {
            logs_endpoint: "https://example.com/v1/logs".to_string(),
            logs_auth_header: "authorization=Bearer test".to_string(),
            metrics_endpoint: None,
            metrics_auth_header: None,
            resource_attributes: Default::default(),
        });
        let kubernetes_stack = mutation
            .mutate(
                stack,
                &StackState::new(Platform::Kubernetes),
                &monitoring_config,
            )
            .await
            .unwrap();
        let worker = kubernetes_stack
            .resources
            .get("test-worker")
            .unwrap()
            .config
            .downcast_ref::<Worker>()
            .unwrap();
        assert!(worker.links.iter().any(|link| link.id() == "secrets"));
        assert!(kubernetes_stack
            .permissions
            .profiles
            .get("test-profile")
            .unwrap()
            .0
            .get("secrets")
            .unwrap()
            .iter()
            .any(|permission| permission.id() == "vault/data-read"));
    }

    /// A stack whose daemon runs on a compute cluster, with `runtime`.
    fn daemon_stack(runtime: Option<alien_core::DaemonRuntime>) -> Stack {
        let mut daemon = Daemon::new("agent".to_string())
            .cluster("compute".to_string())
            .code(alien_core::DaemonCode::Image {
                image: "example.com/agent:latest".to_string(),
            })
            .build();
        daemon.runtime = runtime;
        Stack::new("agents".to_string())
            .add(
                ComputeCluster::new("compute".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .add(daemon, ResourceLifecycle::Live)
            .build()
    }

    fn host_network() -> Option<alien_core::DaemonRuntime> {
        Some(alien_core::DaemonRuntime {
            network_mode: Some("host".to_string()),
            ..Default::default()
        })
    }

    fn with_resource(
        mut state: StackState,
        id: &str,
        resource: alien_core::Resource,
    ) -> StackState {
        let resource_type = resource.resource_type().to_string();
        state.resources.insert(
            id.to_string(),
            StackResourceState::new_pending(
                resource_type,
                resource,
                Some(ResourceLifecycle::Frozen),
                Vec::new(),
            ),
        );
        state
    }

    /// The role that reads host daemons' secrets belongs to the secrets vault, which only a setup
    /// package creates. A new install through one adds the vault; an ordinary release of an
    /// install without it, or a direct setup, does not, so nothing asks for setup; and once a
    /// setup added it, releases keep it, and so does a setup rerun while a host daemon remains.
    #[tokio::test]
    async fn a_host_daemon_stack_gets_the_vault_from_setup_and_keeps_it() {
        let stack = daemon_stack(host_network());
        let config = |setup_run| {
            DeploymentConfig::builder()
                .stack_settings(StackSettings::default())
                .environment_variables(empty_env_snapshot())
                .allow_frozen_changes(false)
                .external_bindings(ExternalBindings::default())
                .setup_run(setup_run)
                .build()
        };
        let new_install = StackState::new(Platform::Aws);
        let cluster = alien_core::Resource::new(ComputeCluster::new("compute".to_string()).build());
        let installed = with_resource(StackState::new(Platform::Aws), "compute", cluster);
        let vault = alien_core::Resource::new(Vault::new(SECRETS_VAULT_ID.to_string()).build());
        let installed_with_vault =
            with_resource(installed.clone(), SECRETS_VAULT_ID, vault.clone());

        let mutation = SecretsVaultMutation;
        assert!(mutation.should_run(&stack, &new_install, &config(false)));
        assert!(!mutation.should_run(&stack, &new_install, &config(true)));
        assert!(!mutation.should_run(&stack, &installed, &config(false)));
        assert!(!mutation.should_run(&stack, &installed, &config(true)));
        assert!(mutation.should_run(&stack, &installed_with_vault, &config(false)));
        assert!(mutation.should_run(&stack, &installed_with_vault, &config(true)));

        // A daemon without host access gets no vault, and other platforms neither add one for
        // the reader nor keep an installed one.
        let isolated = daemon_stack(None);
        assert!(!mutation.should_run(&isolated, &new_install, &config(false)));
        let gcp = StackState::new(Platform::Gcp);
        assert!(!mutation.should_run(&stack, &gcp, &config(false)));
        let gcp_with_vault = with_resource(gcp, SECRETS_VAULT_ID, vault);
        assert!(!mutation.should_run(&isolated, &gcp_with_vault, &config(false)));

        // Once nothing needs the installed vault, a release keeps it and a setup rerun drops it.
        assert!(mutation.should_run(&isolated, &installed_with_vault, &config(false)));
        assert!(!mutation.should_run(&isolated, &installed_with_vault, &config(true)));
    }

    /// A release that drops the last host daemon, or its host access, changes only Live
    /// resources. The installed vault, which setup added for the daemon's secret reader, stays
    /// in the release, so the release needs no setup.
    #[tokio::test]
    async fn a_release_without_host_daemons_keeps_the_installed_vault() {
        let runner = crate::runner::PreflightRunner::new();
        let config = DeploymentConfig::builder()
            .deployment_name("agents".to_string())
            .stack_settings(StackSettings::default())
            .management_config(alien_core::ManagementConfig::Aws(
                alien_core::AwsManagementConfig {
                    managing_role_arn: String::new(),
                },
            ))
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        let installed = runner
            .apply_mutations(
                daemon_stack(host_network()),
                &StackState::new(Platform::Aws),
                &config,
            )
            .await
            .unwrap();
        assert!(installed.resources.contains_key(SECRETS_VAULT_ID));
        let mut state = StackState::new(Platform::Aws);
        for (id, entry) in &installed.resources {
            if entry.lifecycle == ResourceLifecycle::Frozen {
                let mut resource = StackResourceState::new_pending(
                    entry.config.resource_type().to_string(),
                    entry.config.clone(),
                    Some(entry.lifecycle),
                    entry.dependencies.clone(),
                );
                resource.status = alien_core::ResourceStatus::Running;
                state.resources.insert(id.clone(), resource);
            }
        }

        let mut without_daemon = daemon_stack(host_network());
        without_daemon.resources.shift_remove("agent");
        for release in [without_daemon, daemon_stack(None)] {
            let released = runner
                .apply_mutations(release, &state, &config)
                .await
                .unwrap();
            assert!(released.resources.contains_key(SECRETS_VAULT_ID));
            for result in [
                FrozenResourcesUnchangedCheck {
                    platform: Platform::Aws,
                }
                .check_with_config(&installed, &released, &config, Platform::Aws)
                .await
                .unwrap(),
                PermissionProfilesUnchangedCheck
                    .check_with_config(&installed, &released, &config, Platform::Aws)
                    .await
                    .unwrap(),
            ] {
                assert!(result.errors.is_empty(), "{:?}", result.errors);
            }
        }
    }

    #[tokio::test]
    async fn test_skips_machines_without_explicit_secrets_vault() {
        let container = Container::new("test-container".to_string())
            .code(ContainerCode::Image {
                image: "test:latest".to_string(),
            })
            .cpu(ResourceSpec {
                min: "1".to_string(),
                desired: "1".to_string(),
            })
            .memory(ResourceSpec {
                min: "1Gi".to_string(),
                desired: "1Gi".to_string(),
            })
            .port(8080)
            .permissions("test-profile".to_string())
            .build();

        let mut resources = IndexMap::new();
        resources.insert(
            "test-container".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(container),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let mut profiles = IndexMap::new();
        profiles.insert("test-profile".to_string(), PermissionProfile::new());

        let stack = Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources,
            permissions: PermissionsConfig {
                profiles,
                management: ManagementPermissions::Auto,
            },
            supported_platforms: None,
            inputs: vec![],
        };

        let stack_state = StackState::new(Platform::Machines);
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        let mutation = SecretsVaultMutation;

        assert!(!mutation.should_run(&stack, &stack_state, &config));
    }

    #[test]
    fn deployer_secret_inputs_need_the_secrets_vault_on_their_platforms() {
        let mut stack = compute_cluster_stack();
        let stack_state = StackState::new(Platform::Gcp);
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        assert!(!DeployerSecretsVaultMutation.should_run(&stack, &stack_state, &config));

        let mut input = StackInputDefinition {
            id: "databasePassword".to_string(),
            kind: StackInputKind::Secret,
            when: None,
            provided_by: vec![StackInputProvider::Deployer],
            required: true,
            label: "Database password".to_string(),
            description: String::new(),
            placeholder: None,
            default: None,
            platforms: None,
            validation: None,
            generate: None,
            env: Vec::new(),
        };
        stack.inputs = vec![input.clone()];
        assert!(DeployerSecretsVaultMutation.should_run(&stack, &stack_state, &config));

        input.platforms = Some(vec![Platform::Aws]);
        stack.inputs = vec![input.clone()];
        assert!(!DeployerSecretsVaultMutation.should_run(&stack, &stack_state, &config));

        input.platforms = None;
        input.provided_by = vec![StackInputProvider::Developer];
        stack.inputs = vec![input.clone()];
        assert!(!DeployerSecretsVaultMutation.should_run(&stack, &stack_state, &config));

        // Explicit metadata is authoritative; only legacy omission may use
        // complete Secret delivery for a dual-provider input.
        input.provided_by = vec![StackInputProvider::Developer, StackInputProvider::Deployer];
        input.env = vec![StackInputEnvironmentMapping {
            name: "DATABASE_PASSWORD".to_string(),
            target_resources: None,
            var_type: None,
        }];
        stack.inputs = vec![input];
        assert!(DeployerSecretsVaultMutation.should_run(&stack, &stack_state, &config));
        let mut delivered = config.clone();
        delivered.environment_variables.variables = vec![alien_core::EnvironmentVariable {
            name: "DATABASE_PASSWORD".to_string(),
            value: "developer-value".to_string(),
            var_type: alien_core::EnvironmentVariableType::Secret,
            target_resources: None,
        }];
        assert!(delivered.stored_secret_input_ids.is_none());
        assert!(!DeployerSecretsVaultMutation.should_run(&stack, &stack_state, &delivered));
        delivered.stored_secret_input_ids = Some(Vec::new());
        assert!(DeployerSecretsVaultMutation.should_run(&stack, &stack_state, &delivered));
        delivered.stored_secret_input_ids = Some(vec![stack.inputs[0].id.clone()]);
        assert!(!DeployerSecretsVaultMutation.should_run(&stack, &stack_state, &delivered));
    }

    #[test]
    fn stored_dual_secret_presence_avoids_an_unneeded_vault() {
        let mut stack = deployer_secret_stack(&[("api", "api-profile")], &["api"]);
        stack.inputs[0]
            .provided_by
            .push(StackInputProvider::Developer);
        let state = StackState::new(Platform::Gcp);
        let mut config = deployer_secret_config();
        assert!(config.input_values.is_empty());
        assert!(DeployerSecretsVaultMutation.should_run(&stack, &state, &config));
        config.stored_secret_input_ids = Some(vec![stack.inputs[0].id.clone()]);
        assert!(!DeployerSecretsVaultMutation.should_run(&stack, &state, &config));
        assert!(
            deployer_secret_keys_by_profile(&stack, &config, Platform::Gcp)
                .unwrap()
                .is_empty()
        );
        stack.inputs[0].provided_by = vec![StackInputProvider::Deployer];
        assert!(!DeployerSecretsVaultMutation.should_run(&stack, &state, &config));
        assert!(
            deployer_secret_keys_by_profile(&stack, &config, Platform::Gcp)
                .unwrap()
                .is_empty()
        );
        stack.inputs[0]
            .provided_by
            .push(StackInputProvider::Developer);
        config.stored_secret_input_ids = Some(Vec::new());
        assert!(DeployerSecretsVaultMutation.should_run(&stack, &state, &config));
    }

    #[test]
    fn a_protected_install_reads_a_stored_secret_from_the_vault_too() {
        let mut stack = deployer_secret_stack(&[("api", "api-profile")], &["api"]);
        stack.inputs[0]
            .provided_by
            .push(StackInputProvider::Developer);
        let state = StackState::new(Platform::Gcp);
        let mut config = deployer_secret_config();
        config.stored_secret_input_ids = Some(vec![stack.inputs[0].id.clone()]);
        assert!(!DeployerSecretsVaultMutation.should_run(&stack, &state, &config));

        config.stack_settings.signing = Some(
            serde_json::from_value(serde_json::json!({
                "fingerprint": format!("SHA256:{}", "9f2c".repeat(16)),
                "channel": "production",
            }))
            .unwrap(),
        );
        assert!(
            DeployerSecretsVaultMutation.should_run(&stack, &state, &config),
            "the signed release lists the secret for the worker, so the worker needs the vault"
        );
        assert!(
            !deployer_secret_keys_by_profile(&stack, &config, Platform::Gcp)
                .unwrap()
                .is_empty()
        );
    }

    fn secret_daemon_stack() -> Stack {
        let mut stack = deployer_secret_stack(&[], &["daemon"]);
        let daemon = Daemon::new("daemon".to_string())
            .code(alien_core::DaemonCode::Image {
                image: "test:latest".to_string(),
            })
            .cpu(ResourceSpec {
                min: "1".to_string(),
                desired: "1".to_string(),
            })
            .memory(ResourceSpec {
                min: "1Gi".to_string(),
                desired: "1Gi".to_string(),
            })
            .build();
        stack.resources.insert(
            "daemon".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(daemon),
                lifecycle: ResourceLifecycle::Live,
                dependencies: vec![],
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        stack
    }

    #[tokio::test]
    async fn identityless_cloud_daemon_refuses_actual_vault_slots() {
        for platform in [
            Platform::Aws,
            Platform::Gcp,
            Platform::Azure,
            Platform::Kubernetes,
        ] {
            let stack = secret_daemon_stack();
            let mut config = deployer_secret_config();
            if platform == Platform::Kubernetes {
                config.base_platform = Some(Platform::Gcp);
            }
            config.stored_secret_input_ids = Some(Vec::new());
            config.input_values.insert(
                "unrelated".to_string(),
                serde_json::json!("generic-canary-value"),
            );
            let state = StackState::new(platform);
            assert!(DeployerSecretsVaultMutation.should_run(&stack, &state, &config));
            let error = DeployerSecretsVaultMutation
                .mutate(stack, &state, &config)
                .await
                .expect_err("a vault slot requires workload identity");
            assert_eq!(error.code, "RESOURCE_VALIDATION_FAILED");
            let diagnostic = format!("{error} {error:?}");
            assert!(diagnostic.contains("explicit workload permission profile"));
            assert!(!diagnostic.contains("generic-canary-value"));
            assert!(!diagnostic.contains("apiKey"));
        }
        let mut dual = secret_daemon_stack();
        dual.inputs[0]
            .provided_by
            .push(StackInputProvider::Developer);
        let mut config = deployer_secret_config();
        config
            .input_values
            .insert("apiKey".to_string(), serde_json::Value::Null);
        config.stored_secret_input_ids = Some(vec!["unrelated".to_string()]);
        config
            .environment_variables
            .variables
            .push(alien_core::EnvironmentVariable {
                name: "API_KEY".to_string(),
                value: "generic-mapped-value".to_string(),
                var_type: alien_core::EnvironmentVariableType::Secret,
                target_resources: None,
            });
        assert!(
            DeployerSecretsVaultMutation
                .mutate(dual.clone(), &StackState::new(Platform::Gcp), &config)
                .await
                .is_err(),
            "mapped environment names must not bypass workload identity validation"
        );
        config.stored_secret_input_ids = Some(vec!["apiKey".to_string()]);
        let prepared = DeployerSecretsVaultMutation
            .mutate(dual, &StackState::new(Platform::Gcp), &config)
            .await
            .unwrap();
        assert!(prepared.permissions.profiles.is_empty());
        assert_eq!(config.input_values["apiKey"], serde_json::Value::Null);
    }

    #[test]
    fn the_grant_prefix_is_built_only_from_allowed_profiles_and_ends_with_the_separator() {
        for ok in ["web", "jobs-1", "a_b", "W9"] {
            assert!(is_machine_workload_profile_name(ok), "{ok}");
            let prefix = machine_workload_secret_prefix(ok);
            assert_eq!(prefix, format!("hz.{ok}."));
            assert!(prefix.ends_with('.'));
        }
        for bad in ["", "web.admin", "we.b", "a/b", "a*", "a b", "web\u{e9}"] {
            assert!(!is_machine_workload_profile_name(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn identityless_daemon_without_actual_vault_slots_remains_valid() {
        for case in [
            "none",
            "developer",
            "stored-dual",
            "concrete-dual",
            "other-platform",
            "other-target",
        ] {
            let mut stack = secret_daemon_stack();
            let mut config = deployer_secret_config();
            match case {
                "none" => stack.inputs.clear(),
                "developer" => stack.inputs[0].provided_by = vec![StackInputProvider::Developer],
                "stored-dual" | "concrete-dual" => {
                    stack.inputs[0]
                        .provided_by
                        .push(StackInputProvider::Developer);
                    if case == "stored-dual" {
                        config.stored_secret_input_ids = Some(vec!["apiKey".to_string()]);
                    } else {
                        config.input_values.insert(
                            "apiKey".to_string(),
                            serde_json::json!("generic-developer-value"),
                        );
                    }
                }
                "other-platform" => stack.inputs[0].platforms = Some(vec![Platform::Aws]),
                "other-target" => {
                    stack.inputs[0].env[0].target_resources = Some(vec!["other".to_string()])
                }
                _ => unreachable!(),
            }
            let result = DeployerSecretsVaultMutation
                .mutate(stack, &StackState::new(Platform::Gcp), &config)
                .await
                .unwrap();
            assert!(result.permissions.profiles.is_empty(), "{case}");
            assert!(result.resources["daemon"]
                .config
                .downcast_ref::<Daemon>()
                .unwrap()
                .permissions
                .is_none());
        }
        // Non-cloud boundaries retain their existing delivery/refusal handling.
        for platform in [Platform::Machines, Platform::Local, Platform::Kubernetes] {
            let result = DeployerSecretsVaultMutation
                .mutate(
                    secret_daemon_stack(),
                    &StackState::new(platform),
                    &deployer_secret_config(),
                )
                .await
                .unwrap();
            assert!(result.permissions.profiles.is_empty());
        }
    }

    #[tokio::test]
    async fn explicit_daemon_profile_receives_only_its_vault_keys() {
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let mut stack = secret_daemon_stack();
            stack
                .resources
                .get_mut("daemon")
                .unwrap()
                .config
                .downcast_mut::<Daemon>()
                .unwrap()
                .permissions = Some("execution".to_string());
            stack
                .permissions
                .profiles
                .insert("execution".to_string(), PermissionProfile::new());
            let mut other = stack.inputs[0].clone();
            other.id = "otherCredential".to_string();
            other.env[0].target_resources = Some(vec!["other".to_string()]);
            stack.inputs.push(other);
            let result = DeployerSecretsVaultMutation
                .mutate(stack, &StackState::new(platform), &deployer_secret_config())
                .await
                .unwrap();
            let expected = deployer_secrets_read_permission_set(&BTreeSet::from([
                alien_core::deployer_secret_vault_key("apiKey"),
            ]))
            .unwrap();
            assert_eq!(
                deployer_secrets_read_set(&result, "execution").unwrap(),
                expected
            );
            assert_eq!(
                result.permissions.profiles["execution"].0[DEPLOYER_SECRETS_VAULT_ID].len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn installed_aws_machine_stack_without_the_vault_is_left_alone() {
        let container = Container::new("web".to_string())
            .code(ContainerCode::Image {
                image: "test:latest".to_string(),
            })
            .cpu(ResourceSpec {
                min: "1".to_string(),
                desired: "1".to_string(),
            })
            .memory(ResourceSpec {
                min: "1Gi".to_string(),
                desired: "1Gi".to_string(),
            })
            .permissions("web".to_string())
            .build();
        let mut stack = compute_cluster_stack();
        stack.resources.insert(
            "web".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(container),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        stack
            .permissions
            .profiles
            .insert("web".to_string(), PermissionProfile::new());
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        // An installed stack has resources in its state already.
        let mut state = StackState::new(Platform::Aws);
        for (id, entry) in stack.resources.iter() {
            if id == "web" {
                continue;
            }
            state.resources.insert(
                id.clone(),
                alien_core::StackResourceState::new_pending(
                    entry.config.resource_type().to_string(),
                    entry.config.clone(),
                    Some(entry.lifecycle),
                    Vec::new(),
                ),
            );
        }
        assert!(!state.resources.is_empty());
        assert!(!SecretsVaultMutation.should_run(&stack, &state, &config));
    }

    #[tokio::test]
    async fn setup_rerun_opts_an_installed_aws_machine_stack_in() {
        let container = Container::new("web".to_string())
            .code(ContainerCode::Image {
                image: "test:latest".to_string(),
            })
            .cpu(ResourceSpec {
                min: "1".to_string(),
                desired: "1".to_string(),
            })
            .memory(ResourceSpec {
                min: "1Gi".to_string(),
                desired: "1Gi".to_string(),
            })
            .permissions("web".to_string())
            .build();
        let mut stack = compute_cluster_stack();
        stack.resources.insert(
            "web".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(container),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        stack
            .permissions
            .profiles
            .insert("web".to_string(), PermissionProfile::new());
        let mut config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        // An installed stack has resources in its state already.
        let mut state = StackState::new(Platform::Aws);
        for (id, entry) in stack.resources.iter() {
            if id == "web" {
                continue;
            }
            state.resources.insert(
                id.clone(),
                alien_core::StackResourceState::new_pending(
                    entry.config.resource_type().to_string(),
                    entry.config.clone(),
                    Some(entry.lifecycle),
                    Vec::new(),
                ),
            );
        }
        assert!(!state.resources.is_empty());
        assert!(!SecretsVaultMutation.should_run(&stack, &state, &config));
        config.setup_run = true;
        assert!(SecretsVaultMutation.should_run(&stack, &state, &config));
    }

    /// An AWS install made before the machine workload grant existed: a worker
    /// gave it the vault, its profile holds only `vault/data-read`. The
    /// recorded service accounts are what an ordinary release can see.
    async fn installed_worker_and_container_install() -> (Stack, StackState, Stack) {
        let container = Container::new("web".to_string())
            .code(ContainerCode::Image {
                image: "test:latest".to_string(),
            })
            .cpu(ResourceSpec {
                min: "1".to_string(),
                desired: "1".to_string(),
            })
            .memory(ResourceSpec {
                min: "1Gi".to_string(),
                desired: "1Gi".to_string(),
            })
            .permissions("execution".to_string())
            .build();
        let worker = Worker::new("api".to_string())
            .code(WorkerCode::Image {
                image: "test:latest".to_string(),
            })
            .permissions("execution".to_string())
            .build();
        let entry = |config: alien_core::Resource| ResourceEntry {
            config,
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        };
        let mut stack = compute_cluster_stack();
        stack.resources.insert(
            "web".to_string(),
            entry(alien_core::Resource::new(container)),
        );
        stack
            .resources
            .insert("api".to_string(), entry(alien_core::Resource::new(worker)));
        stack
            .resources
            .insert("management".to_string(), remote_stack_management_entry());
        stack
            .permissions
            .profiles
            .insert("execution".to_string(), PermissionProfile::new());

        // The state the install had before the vault: only the cluster.
        let mut state = StackState::new(Platform::Aws);
        let cluster = &stack.resources["compute"];
        state.resources.insert(
            "compute".to_string(),
            StackResourceState::new_pending(
                cluster.config.resource_type().to_string(),
                cluster.config.clone(),
                Some(cluster.lifecycle),
                Vec::new(),
            ),
        );
        let config = machine_config();
        // The setup the old manager ran: the vault, no machine workload grant.
        let setup = SecretsVaultMutation
            .mutate(stack.clone(), &state, &config)
            .await
            .unwrap();
        let setup = ServiceAccountMutation
            .mutate(setup, &state, &config)
            .await
            .unwrap();
        assert!(!has_machine_grant(&setup, "execution"), "old install");
        for (id, entry) in &setup.resources {
            if entry.lifecycle == ResourceLifecycle::Frozen {
                let mut resource = StackResourceState::new_pending(
                    entry.config.resource_type().to_string(),
                    entry.config.clone(),
                    Some(entry.lifecycle),
                    entry.dependencies.clone(),
                );
                resource.status = alien_core::ResourceStatus::Running;
                state.resources.insert(id.clone(), resource);
            }
        }
        (stack, state, setup)
    }

    fn machine_config() -> DeploymentConfig {
        DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build()
    }

    fn has_machine_grant(stack: &Stack, profile: &str) -> bool {
        stack.permissions.profiles[profile]
            .0
            .get("secrets")
            .into_iter()
            .flatten()
            .any(|reference| reference.id() == MACHINE_WORKLOAD_SECRETS_READ_ID)
    }

    #[tokio::test]
    async fn an_installed_stack_with_a_worker_vault_is_not_opted_in_on_release() {
        let (stack, state, setup) = installed_worker_and_container_install().await;
        assert!(state.resources.contains_key(SECRETS_VAULT_ID));
        let config = machine_config();
        let updated = SecretsVaultMutation
            .mutate(stack, &state, &config)
            .await
            .unwrap();
        let updated = ServiceAccountMutation
            .mutate(updated, &state, &config)
            .await
            .unwrap();
        assert_eq!(updated.permissions.profiles, setup.permissions.profiles);
        for result in [
            PermissionProfilesUnchangedCheck
                .check_with_config(&setup, &updated, &config, Platform::Aws)
                .await
                .unwrap(),
            FrozenResourcesUnchangedCheck {
                platform: Platform::Aws,
            }
            .check_with_config(&setup, &updated, &config, Platform::Aws)
            .await
            .unwrap(),
        ] {
            assert!(result.errors.is_empty(), "{:?}", result.errors);
        }

        assert!(!machine_secrets_opted_in(&state, &config));
        assert!(!machine_secrets_installed(&state));

        // Re-running setup opts it in.
        let mut setup_config = machine_config();
        setup_config.setup_run = true;
        assert!(machine_secrets_opted_in(&state, &setup_config));
    }

    #[tokio::test]
    async fn an_installed_stack_that_has_the_machine_grant_keeps_it() {
        let (stack, mut state, _) = installed_worker_and_container_install().await;
        // Setup was re-run after the grant shipped.
        let mut setup_config = machine_config();
        setup_config.setup_run = true;
        let setup = SecretsVaultMutation
            .mutate(stack.clone(), &state, &setup_config)
            .await
            .unwrap();
        let setup = ServiceAccountMutation
            .mutate(setup, &state, &setup_config)
            .await
            .unwrap();
        assert!(has_machine_grant(&setup, "execution"));
        let account = setup.resources["execution-sa"].clone();
        state.resources.insert(
            "execution-sa".to_string(),
            StackResourceState::new_pending(
                account.config.resource_type().to_string(),
                account.config.clone(),
                Some(account.lifecycle),
                account.dependencies.clone(),
            ),
        );
        let config = machine_config();
        assert!(machine_secrets_installed(&state));
        assert!(machine_secrets_opted_in(&state, &config));

        let updated = SecretsVaultMutation
            .mutate(stack, &state, &config)
            .await
            .unwrap();
        let updated = ServiceAccountMutation
            .mutate(updated, &state, &config)
            .await
            .unwrap();
        assert!(has_machine_grant(&updated, "execution"));
        assert_eq!(updated.permissions.profiles, setup.permissions.profiles);
        let result = PermissionProfilesUnchangedCheck
            .check_with_config(&setup, &updated, &config, Platform::Aws)
            .await
            .unwrap();
        assert!(result.errors.is_empty(), "{:?}", result.errors);
    }

    #[tokio::test]
    async fn machine_workloads_read_only_their_own_profiles_secret_values_on_aws() {
        let container = |id: &str, profile: &str| {
            let container = Container::new(id.to_string())
                .code(ContainerCode::Image {
                    image: "test:latest".to_string(),
                })
                .cpu(ResourceSpec {
                    min: "1".to_string(),
                    desired: "1".to_string(),
                })
                .memory(ResourceSpec {
                    min: "1Gi".to_string(),
                    desired: "1Gi".to_string(),
                })
                .permissions(profile.to_string())
                .build();
            ResourceEntry {
                config: alien_core::Resource::new(container),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            }
        };
        let mut stack = compute_cluster_stack();
        stack
            .resources
            .insert("web".to_string(), container("web", "web"));
        stack
            .resources
            .insert("jobs".to_string(), container("jobs", "jobs"));
        stack
            .resources
            .insert("admin".to_string(), container("admin", "web.admin"));
        stack
            .resources
            .insert("management".to_string(), remote_stack_management_entry());
        stack
            .permissions
            .profiles
            .insert("web".to_string(), PermissionProfile::new());
        stack
            .permissions
            .profiles
            .insert("web.admin".to_string(), PermissionProfile::new());
        stack
            .permissions
            .profiles
            .insert("jobs".to_string(), PermissionProfile::new());
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        let state = StackState::new(Platform::Aws);

        assert!(SecretsVaultMutation.should_run(&stack, &state, &config));
        let mutated = SecretsVaultMutation
            .mutate(stack.clone(), &state, &config)
            .await
            .unwrap();
        assert!(mutated.resources.contains_key("secrets"));

        let aws_resources = |profile: &str| -> Vec<String> {
            mutated.permissions.profiles[profile]
                .0
                .get("secrets")
                .into_iter()
                .flatten()
                .filter(|reference| reference.id() == MACHINE_WORKLOAD_SECRETS_READ_ID)
                .flat_map(|reference| match reference {
                    PermissionSetReference::Inline(set) => {
                        serde_json::to_string(set).into_iter().collect::<Vec<_>>()
                    }
                    PermissionSetReference::Name(_) => panic!("expected the inline grant"),
                })
                .collect()
        };
        let web = aws_resources("web");
        assert_eq!(web.len(), 1);
        assert!(web[0].contains("${resourceName}-hz.web.*"), "{}", web[0]);
        assert!(web[0].contains("ssm:GetParameter"));
        assert!(
            !web[0].contains("hz.jobs."),
            "no other profile's values: {}",
            web[0]
        );
        assert!(!web[0].contains("PutParameter") && !web[0].contains("DeleteParameter"));
        assert!(aws_resources("jobs")[0].contains("${resourceName}-hz.jobs.*"));
        // `web.admin` would fall inside the `web` prefix, so it gets no grant.
        assert!(
            !web[0].contains("hz.web.admin"),
            "no grant for a dotted profile: {}",
            web[0]
        );
        assert!(aws_resources("web.admin").is_empty());

        // Running it again changes nothing.
        let again = SecretsVaultMutation
            .mutate(mutated.clone(), &state, &config)
            .await
            .unwrap();
        assert_eq!(
            again.permissions.profiles["web"].0["secrets"].len(),
            mutated.permissions.profiles["web"].0["secrets"].len()
        );

        // Not on the other clouds, which keep their values in Horizon for now.
        let gcp = StackState::new(Platform::Gcp);
        assert!(!SecretsVaultMutation.should_run(&stack, &gcp, &config));
    }

    #[tokio::test]
    async fn runtime_less_container_gets_no_vault_link_or_read_permission() {
        let container = Container::new("test-container".to_string())
            .code(ContainerCode::Image {
                image: "test:latest".to_string(),
            })
            .cpu(ResourceSpec {
                min: "1".to_string(),
                desired: "1".to_string(),
            })
            .memory(ResourceSpec {
                min: "1Gi".to_string(),
                desired: "1Gi".to_string(),
            })
            .port(8080)
            .permissions("test-profile".to_string())
            .build();

        let mut resources = IndexMap::new();
        resources.insert(
            "test-container".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(container),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let mut profiles = IndexMap::new();
        profiles.insert("test-profile".to_string(), PermissionProfile::new());

        let stack = Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources,
            permissions: PermissionsConfig {
                profiles,
                management: ManagementPermissions::Auto,
            },
            supported_platforms: None,
            inputs: vec![],
        };

        let stack_state = StackState::new(Platform::Aws);
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        let mutation = SecretsVaultMutation;
        let result_stack = mutation.mutate(stack, &stack_state, &config).await.unwrap();

        // The hosting layer projects Container secrets before process start.
        let container_entry = result_stack.resources.get("test-container").unwrap();
        let container = container_entry.config.downcast_ref::<Container>().unwrap();
        assert!(
            container.links.iter().all(|link| link.id() != "secrets"),
            "runtime-less Container must not receive the secrets vault binding"
        );

        let container_profile = result_stack
            .permissions
            .profiles
            .get("test-profile")
            .unwrap();
        assert!(
            !container_profile.0.contains_key("secrets"),
            "runtime-less Container profile must not get vault data-plane access"
        );
    }

    fn deployer_secret_container(id: &str, profile: &str) -> ResourceEntry {
        ResourceEntry {
            config: alien_core::Resource::new(
                Container::new(id.to_string())
                    .code(ContainerCode::Image {
                        image: "test:latest".to_string(),
                    })
                    .cpu(ResourceSpec {
                        min: "1".to_string(),
                        desired: "1".to_string(),
                    })
                    .memory(ResourceSpec {
                        min: "1Gi".to_string(),
                        desired: "1Gi".to_string(),
                    })
                    .port(8080)
                    .permissions(profile.to_string())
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

    /// A stack with containers `(id, profile)` and an `apiKey` deployer secret
    /// mapped into `targets`.
    fn deployer_secret_stack(containers: &[(&str, &str)], targets: &[&str]) -> Stack {
        let mut resources = IndexMap::new();
        let mut profiles = IndexMap::new();
        for (id, profile) in containers {
            resources.insert(id.to_string(), deployer_secret_container(id, profile));
            profiles.insert(profile.to_string(), PermissionProfile::new());
        }
        Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources,
            permissions: PermissionsConfig {
                profiles,
                management: ManagementPermissions::Auto,
            },
            supported_platforms: None,
            inputs: vec![StackInputDefinition {
                id: "apiKey".to_string(),
                kind: StackInputKind::Secret,
                when: None,
                provided_by: vec![StackInputProvider::Deployer],
                required: true,
                label: "API key".to_string(),
                description: String::new(),
                placeholder: None,
                default: None,
                platforms: None,
                validation: None,
                generate: None,
                env: vec![StackInputEnvironmentMapping {
                    name: "API_KEY".to_string(),
                    target_resources: Some(targets.iter().map(|t| t.to_string()).collect()),
                    var_type: None,
                }],
            }],
        }
    }

    fn deployer_secret_config() -> DeploymentConfig {
        DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build()
    }

    /// Every string value under a `key` field anywhere in `value`.
    fn collect_strings_under(value: &serde_json::Value, key: &str, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    match v {
                        serde_json::Value::String(text) if k == key => out.push(text.clone()),
                        _ => collect_strings_under(v, key, out),
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    collect_strings_under(item, key, out);
                }
            }
            _ => {}
        }
    }

    /// The inline read set a profile got on the secrets vault, if any.
    fn deployer_secrets_read_set(stack: &Stack, profile: &str) -> Option<PermissionSet> {
        stack.permissions.profiles[profile]
            .0
            .get(DEPLOYER_SECRETS_VAULT_ID)?
            .iter()
            .find(|set| set.id() == DEPLOYER_SECRETS_READ_ID)
            .and_then(|set| set.resolve(|_| None))
    }

    /// The hosting layer reads a cloud-hosted workload's deployer secrets with
    /// the workload's own identity. That identity may read exactly the slots
    /// mapped into it: rendered for each cloud, the grant names those slots,
    /// spelled as the location the deployer writes to, and nothing else in
    /// the vault. Kubernetes and Local deliver them without the workload
    /// reading the vault.
    #[tokio::test]
    async fn cloud_workloads_may_read_exactly_their_deployer_secret_slots() {
        let stack =
            || deployer_secret_stack(&[("api", "api-profile"), ("web", "web-profile")], &["api"]);
        let config = deployer_secret_config();
        let key = alien_core::deployer_secret_vault_key("apiKey");
        let location_context = alien_core::DeployerSecretLocationContext::default();

        // AWS: ssm:GetParameter on exactly the slot's parameter.
        let aws = DeployerSecretsVaultMutation
            .mutate(stack(), &StackState::new(Platform::Aws), &config)
            .await
            .unwrap();
        assert!(deployer_secrets_read_set(&aws, "web-profile").is_none());
        let set = deployer_secrets_read_set(&aws, "api-profile").expect("api reads its slot");
        let context = alien_permissions::PermissionContext::new()
            .with_aws_account_id("123456789012")
            .with_aws_region("us-east-1")
            .with_resource_name("acme-deployer-secrets");
        let policy = alien_permissions::generators::AwsRuntimePermissionsGenerator::new()
            .generate_policy(&set, alien_permissions::BindingTarget::Resource, &context)
            .unwrap();
        let location = alien_core::deployer_secret_location(
            &alien_core::VaultBinding::parameter_store("acme-deployer-secrets"),
            &key,
            &location_context,
        )
        .unwrap();
        let policy = serde_json::to_value(&policy).unwrap();
        let statement = &policy["Statement"][0];
        assert_eq!(statement["Action"], serde_json::json!(["ssm:GetParameter"]));
        assert_eq!(
            statement["Resource"],
            serde_json::json!([format!(
                "arn:aws:ssm:us-east-1:123456789012:parameter/{}",
                location.name
            )])
        );

        // GCP: Secret Manager accessor conditioned on exactly the slot.
        let gcp = DeployerSecretsVaultMutation
            .mutate(stack(), &StackState::new(Platform::Gcp), &config)
            .await
            .unwrap();
        let set = deployer_secrets_read_set(&gcp, "api-profile").expect("api reads its slot");
        let context = alien_permissions::PermissionContext::new()
            .with_project_name("acme-prod")
            .with_project_number("424242")
            .with_resource_name("acme-deployer-secrets");
        let plan = alien_permissions::generators::GcpRuntimePermissionsGenerator::new()
            .generate_grant_plan(&set, alien_permissions::BindingTarget::Resource, &context)
            .unwrap();
        let secret = format!(
            "projects/424242/secrets/{}",
            alien_core::deployer_secret_location(
                &alien_core::VaultBinding::secret_manager("acme-deployer-secrets"),
                &key,
                &location_context,
            )
            .unwrap()
            .name
        );
        let plan = serde_json::to_value(&plan).unwrap();
        let mut expressions = Vec::new();
        collect_strings_under(&plan, "expression", &mut expressions);
        assert_eq!(
            expressions,
            vec![format!(
                "resource.name == \"{secret}\" || resource.name.startsWith(\"{secret}/\")"
            )],
            "the condition names exactly the slot: {plan}"
        );
        let plan = plan.to_string();
        assert!(
            plan.contains("roles/secretmanager.secretAccessor"),
            "{plan}"
        );
        assert!(!plan.contains("roles/secretmanager.viewer"), "{plan}");

        // Azure: Key Vault Secrets User on exactly the slot's secret.
        let azure = DeployerSecretsVaultMutation
            .mutate(stack(), &StackState::new(Platform::Azure), &config)
            .await
            .unwrap();
        let set = deployer_secrets_read_set(&azure, "api-profile").expect("api reads its slot");
        let context = alien_permissions::PermissionContext::new()
            .with_subscription_id("sub-1")
            .with_resource_group("rg-1")
            .with_resource_name("acmesecrets7f3a");
        let plan = alien_permissions::generators::AzureRuntimePermissionsGenerator::new()
            .generate_grant_plan(&set, alien_permissions::BindingTarget::Resource, &context)
            .unwrap();
        assert_eq!(plan.bindings.len(), 1);
        assert_eq!(plan.bindings[0].scope, "/subscriptions/sub-1/resourceGroups/rg-1/providers/Microsoft.KeyVault/vaults/acmesecrets7f3a");

        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let result = DeployerSecretsVaultMutation
                .mutate(stack(), &StackState::new(platform), &config)
                .await
                .unwrap();
            let api = result.resources["api"]
                .config
                .downcast_ref::<Container>()
                .unwrap();
            assert!(
                api.links
                    .iter()
                    .all(|link| link.id() != DEPLOYER_SECRETS_VAULT_ID),
                "the hosting layer reads the slot; the container needs no vault binding"
            );
            assert!(
                result.permissions.profiles["api-profile"].0[DEPLOYER_SECRETS_VAULT_ID]
                    .iter()
                    .all(|set| set.id() != "vault/data-read"),
                "{platform:?}: no whole-vault read"
            );
        }

        for platform in [Platform::Kubernetes, Platform::Local] {
            let result = DeployerSecretsVaultMutation
                .mutate(stack(), &StackState::new(platform), &config)
                .await
                .unwrap();
            assert!(
                deployer_secrets_read_set(&result, "api-profile").is_none(),
                "{platform:?}"
            );
        }
    }

    /// Workloads that share a permission profile share one cloud identity, so
    /// two that receive different deployer secrets cannot share a profile.
    #[tokio::test]
    async fn broad_workload_vault_grants_cannot_reopen_other_slots() {
        for scope in ["deployer", DEPLOYER_SECRETS_VAULT_ID] {
            for permission in [
                "vault/data-read",
                "vault/data-write",
                "vault/data_read",
                "vault/data_write",
                "vault/provision",
            ] {
                for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
                    let mut stack = deployer_secret_stack(
                        &[("api", "api-profile"), ("web", "web-profile")],
                        &["api"],
                    );
                    stack.permissions.profiles.insert(
                        "web-profile".into(),
                        PermissionProfile::new().resource(scope, [permission]),
                    );
                    let error = DeployerSecretsVaultMutation
                        .mutate(stack, &StackState::new(platform), &deployer_secret_config())
                        .await
                        .unwrap_err();
                    assert!(
                        error.to_string().contains("overlaps deployer secrets"),
                        "{platform} {scope} {permission}: {error}"
                    );
                }
            }
        }
        let mut stack = deployer_secret_stack(&[("api", "api-profile")], &["api"]);
        stack.permissions.profiles.insert(
            "api-profile".into(),
            PermissionProfile::new().resource("secrets", ["vault/data-read"]),
        );
        DeployerSecretsVaultMutation
            .mutate(
                stack,
                &StackState::new(Platform::Aws),
                &deployer_secret_config(),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stack_wide_workload_grants_keep_only_mapped_aws_slots() {
        for permission in [
            "vault/data-read",
            "vault/data_read",
            "vault/data-write",
            "vault/data_write",
            "vault/provision",
        ] {
            for inline in [false, true] {
                for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
                    let mut stack = deployer_secret_stack(
                        &[("api", "api-profile"), ("web", "web-profile")],
                        &["api"],
                    );
                    let mut other = stack.inputs[0].clone();
                    other.id = "webKey".to_string();
                    other.env[0].target_resources = Some(vec!["web".to_string()]);
                    stack.inputs.push(other);
                    for (id, providers) in [
                        ("storedKey", vec![alien_core::StackInputProvider::Deployer]),
                        (
                            "storedDual",
                            vec![
                                alien_core::StackInputProvider::Developer,
                                alien_core::StackInputProvider::Deployer,
                            ],
                        ),
                    ] {
                        let mut stored = stack.inputs[0].clone();
                        stored.id = id.to_string();
                        stored.provided_by = providers;
                        stack.inputs.push(stored);
                    }
                    let mut config = deployer_secret_config();
                    config.stored_secret_input_ids =
                        Some(vec!["storedKey".into(), "storedDual".into()]);
                    // Also protect a profile that has no mapped slots.
                    for name in ["api-profile", "web-profile", "unmapped"] {
                        let grant = if inline {
                            PermissionSetReference::from_inline(
                                alien_permissions::get_permission_set(permission)
                                    .unwrap()
                                    .clone(),
                            )
                        } else {
                            PermissionSetReference::from_name(permission)
                        };
                        stack
                            .permissions
                            .profiles
                            .insert(name.into(), PermissionProfile::new().global([grant]));
                    }
                    let prepared = DeployerSecretsVaultMutation
                        .mutate(stack, &StackState::new(platform), &config)
                        .await
                        .unwrap();
                    for (name, denied_keys) in [
                        ("api-profile", vec!["stored-dual", "stored-key", "web-key"]),
                        ("web-profile", vec!["api-key", "stored-dual", "stored-key"]),
                        (
                            "unmapped",
                            vec!["api-key", "stored-dual", "stored-key", "web-key"],
                        ),
                    ] {
                        let grants = &prepared.permissions.profiles[name].0["*"];
                        let guard = grants
                            .iter()
                            .find(|grant| grant.id() == "vault/protect-unmapped-deployer-secrets");
                        if platform != Platform::Aws {
                            assert!(guard.is_none());
                            continue;
                        }
                        let set = guard.unwrap().resolve(|_| None).unwrap();
                        let policy =
                            alien_permissions::generators::AwsRuntimePermissionsGenerator::new()
                                .generate_policy(
                                    &set,
                                    alien_permissions::BindingTarget::Stack,
                                    &alien_permissions::PermissionContext::new()
                                        .with_aws_account_id("123456789012")
                                        .with_aws_region("us-east-1")
                                        .with_stack_prefix("acme"),
                                )
                                .unwrap();
                        assert_eq!(policy.statement.len(), 3);
                        assert!(policy
                            .statement
                            .iter()
                            .all(|statement| statement.effect == "Deny"));
                        let slots = &policy.statement[2];
                        assert_eq!(slots.resource, denied_keys.iter().map(|key| format!("arn:aws:ssm:us-east-1:123456789012:parameter/acme-deployer-secrets-{key}")).collect::<Vec<_>>());
                        assert_eq!(slots.action, ["ssm:GetParameter*"]);
                        let writes = &policy.statement[0];
                        assert_eq!(writes.resource, ["arn:aws:ssm:us-east-1:123456789012:parameter/acme-deployer-secrets-*"]);
                        assert_eq!(
                            writes.action,
                            [
                                "ssm:PutParameter",
                                "ssm:DeleteParameter*",
                                "ssm:LabelParameterVersion",
                                "ssm:UnlabelParameterVersion",
                                "ssm:AddTagsToResource",
                                "ssm:RemoveTagsFromResource",
                                "ssm:PutResourcePolicy",
                                "ssm:DeleteResourcePolicy"
                            ]
                        );
                        assert_eq!(policy.statement[1].action, ["ssm:GetParametersByPath"]);
                        assert_eq!(
                            policy.statement[1].resource,
                            ["arn:aws:ssm:us-east-1:123456789012:parameter/"]
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn broad_profiles_protect_future_slots_before_and_after_native_inputs() {
        for has_input in [false, true] {
            let mut stack = deployer_secret_stack(&[("api", "api-profile")], &["api"]);
            if !has_input {
                stack.inputs.clear();
            }
            stack.permissions.profiles.insert(
                "api-profile".into(),
                PermissionProfile::new().global(["vault/data-write"]),
            );
            let state = StackState::new(Platform::Aws);
            let config = deployer_secret_config();
            assert!(DeployerSecretsVaultMutation.should_run(&stack, &state, &config));
            let prepared = DeployerSecretsVaultMutation
                .mutate(stack, &state, &config)
                .await
                .unwrap();
            assert_eq!(
                prepared.resources.contains_key(DEPLOYER_SECRETS_VAULT_ID),
                has_input
            );
            let guard = prepared.permissions.profiles["api-profile"].0["*"]
                .iter()
                .find(|grant| grant.id() == "vault/protect-unmapped-deployer-secrets")
                .unwrap()
                .resolve(|_| None)
                .unwrap();
            let policy = alien_permissions::generators::AwsRuntimePermissionsGenerator::new()
                .generate_policy(
                    &guard,
                    alien_permissions::BindingTarget::Stack,
                    &alien_permissions::PermissionContext::new()
                        .with_aws_account_id("123456789012")
                        .with_aws_region("us-east-1")
                        .with_stack_prefix("acme"),
                )
                .unwrap();
            assert_eq!(
                policy.statement.len(),
                2,
                "no current key needs a read deny"
            );
            assert!(policy.statement[0]
                .action
                .contains(&"ssm:PutParameter".to_string()));
            assert_eq!(
                policy.statement[0].resource,
                ["arn:aws:ssm:us-east-1:123456789012:parameter/acme-deployer-secrets-*"]
            );
        }
    }

    #[tokio::test]
    async fn workloads_sharing_a_profile_must_receive_the_same_deployer_secrets() {
        let config = deployer_secret_config();
        let state = StackState::new(Platform::Aws);

        let mixed = deployer_secret_stack(&[("api", "shared"), ("web", "shared")], &["api"]);
        let error = DeployerSecretsVaultMutation
            .mutate(mixed, &state, &config)
            .await
            .expect_err("a profile shared with a workload that gets no secret must be refused");
        assert_eq!(error.code, "RESOURCE_VALIDATION_FAILED");
        let message = error.to_string();
        assert!(
            message.contains("share permission profile 'shared'"),
            "{message}"
        );

        // A secret the developer may also provide, with a stored developer
        // value, is not a slot: nothing reads it from the vault, so it neither
        // blocks the shared profile nor grants anything.
        let mut developer_valued =
            deployer_secret_stack(&[("api", "shared"), ("web", "shared")], &["api"]);
        developer_valued.inputs[0].provided_by =
            vec![StackInputProvider::Developer, StackInputProvider::Deployer];
        let mut with_value = deployer_secret_config();
        with_value.input_values.insert(
            "apiKey".to_string(),
            serde_json::json!("from-the-developer"),
        );
        let result = DeployerSecretsVaultMutation
            .mutate(developer_valued.clone(), &state, &with_value)
            .await
            .expect("a developer-valued secret is no slot and cannot block the profile");
        assert!(deployer_secrets_read_set(&result, "shared").is_none());
        // Without the developer value it is a slot again, so it is refused.
        assert!(DeployerSecretsVaultMutation
            .mutate(developer_valued, &state, &config)
            .await
            .is_err());

        let same = deployer_secret_stack(&[("api", "shared"), ("web", "shared")], &["api", "web"]);
        let result = DeployerSecretsVaultMutation
            .mutate(same, &state, &config)
            .await
            .unwrap();
        assert!(deployer_secrets_read_set(&result, "shared").is_some());
    }

    #[tokio::test]
    async fn imported_slot_grants_survive_stored_input_edits() {
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let mut stack = deployer_secret_stack(&[("api", "api-profile")], &["api"]);
            stack.inputs[0].provided_by =
                vec![StackInputProvider::Developer, StackInputProvider::Deployer];
            for id in ["searchKey", "modelKey"] {
                let mut input = stack.inputs[0].clone();
                input.id = id.to_string();
                input.env[0].name = format!("{id}_ENV");
                stack.inputs.push(input);
            }
            let mut state = StackState::new(platform);
            let setup_config = deployer_secret_config();
            let setup = DeployerSecretsVaultMutation
                .mutate(stack.clone(), &state, &setup_config)
                .await
                .unwrap();
            let setup = ServiceAccountMutation
                .mutate(setup, &state, &setup_config)
                .await
                .unwrap();
            for (id, entry) in &setup.resources {
                if entry.lifecycle == ResourceLifecycle::Frozen {
                    let mut resource = StackResourceState::new_pending(
                        entry.config.resource_type().to_string(),
                        entry.config.clone(),
                        Some(entry.lifecycle),
                        entry.dependencies.clone(),
                    );
                    resource.status = alien_core::ResourceStatus::Running;
                    state.resources.insert(id.clone(), resource);
                }
            }
            // The package imports three slots. The first apply has two stored developer
            // values; an input PATCH supplies the third before any release is installed.
            for stored_ids in [
                vec!["apiKey", "modelKey"],
                vec!["apiKey", "modelKey", "searchKey"],
                vec![],
            ] {
                let mut config = deployer_secret_config();
                config.stored_secret_input_ids =
                    Some(stored_ids.iter().map(|id| id.to_string()).collect());
                assert!(DeployerSecretsVaultMutation.should_run(&stack, &state, &config));
                let updated = DeployerSecretsVaultMutation
                    .mutate(stack.clone(), &state, &config)
                    .await
                    .unwrap();
                let updated = ServiceAccountMutation
                    .mutate(updated, &state, &config)
                    .await
                    .unwrap();
                assert_eq!(updated.permissions.profiles, setup.permissions.profiles);
                assert_eq!(
                    updated.resources["api-profile-sa"].config,
                    setup.resources["api-profile-sa"].config
                );
                assert!(updated.resources.contains_key(DEPLOYER_SECRETS_VAULT_ID));
                for result in [
                    PermissionProfilesUnchangedCheck
                        .check_with_config(&setup, &updated, &config, platform)
                        .await
                        .unwrap(),
                    FrozenResourcesUnchangedCheck { platform }
                        .check_with_config(&setup, &updated, &config, platform)
                        .await
                        .unwrap(),
                ] {
                    assert!(
                        result.errors.is_empty(),
                        "{platform:?}: {:?}",
                        result.errors
                    );
                }
            }
            let mut added = stack.clone();
            let mut input = added.inputs[0].clone();
            input.id = "newKey".to_string();
            added.inputs.push(input);
            let updated = DeployerSecretsVaultMutation
                .mutate(added, &state, &setup_config)
                .await
                .unwrap();
            let result = PermissionProfilesUnchangedCheck
                .check_with_config(&setup, &updated, &setup_config, platform)
                .await
                .unwrap();
            assert!(!result.errors.is_empty(), "a new slot still requires setup");

            let mut moved = stack;
            moved
                .resources
                .get_mut("api")
                .unwrap()
                .config
                .downcast_mut::<Container>()
                .unwrap()
                .permissions = "replacement".to_string();
            moved
                .permissions
                .profiles
                .insert("replacement".to_string(), PermissionProfile::new());
            let updated = DeployerSecretsVaultMutation
                .mutate(moved, &state, &setup_config)
                .await
                .unwrap();
            let updated = ServiceAccountMutation
                .mutate(updated, &state, &setup_config)
                .await
                .unwrap();
            let result = FrozenResourcesUnchangedCheck { platform }
                .check_with_config(&setup, &updated, &setup_config, platform)
                .await
                .unwrap();
            assert!(
                !result.errors.is_empty(),
                "moving a slot to another identity still requires setup"
            );
        }
    }

    /// A release that drops a deployer secret input mapped to a workload changes nothing the
    /// developer declared on that workload's identity except the read grant the input implied.
    /// Records what preparation produces for the installed stack and for the release without
    /// the input.
    async fn prepared_with_and_without_the_input(
        platform: Platform,
    ) -> (Stack, Stack, DeploymentConfig) {
        let stack = deployer_secret_stack(&[("api", "api")], &["api"]);
        let mut release = stack.clone();
        release.inputs.clear();
        prepared_pair(platform, stack, release).await
    }

    /// Prepares `installed` as setup would, records its frozen resources as installed state,
    /// then prepares `release` against that state as an update does.
    async fn prepared_pair(
        platform: Platform,
        stack: Stack,
        release: Stack,
    ) -> (Stack, Stack, DeploymentConfig) {
        let mut state = StackState::new(platform);
        let config = deployer_secret_config();
        let prepare = |stack: Stack, state: StackState| {
            let config = config.clone();
            async move {
                let stack = DeployerSecretsVaultMutation
                    .mutate(stack, &state, &config)
                    .await
                    .unwrap();
                ServiceAccountMutation
                    .mutate(stack, &state, &config)
                    .await
                    .unwrap()
            }
        };
        let installed = prepare(stack, state.clone()).await;
        for (id, entry) in &installed.resources {
            if entry.lifecycle == ResourceLifecycle::Frozen {
                let mut resource = StackResourceState::new_pending(
                    entry.config.resource_type().to_string(),
                    entry.config.clone(),
                    Some(entry.lifecycle),
                    entry.dependencies.clone(),
                );
                resource.status = alien_core::ResourceStatus::Running;
                state.resources.insert(id.clone(), resource);
            }
        }
        let updated = prepare(release, state).await;
        (installed, updated, config)
    }

    /// `stack` with `count` secret inputs `key0..` mapped to the `api` container.
    fn stack_with_secrets(count: usize) -> Stack {
        let mut stack = deployer_secret_stack(&[("api", "api")], &["api"]);
        let template = stack.inputs[0].clone();
        stack.inputs = (0..count)
            .map(|index| {
                let mut input = template.clone();
                input.id = format!("key{index}");
                input.env[0].name = format!("KEY_{index}");
                input
            })
            .collect();
        stack
    }

    async fn setup_check_errors(
        platform: Platform,
        installed: &Stack,
        updated: &Stack,
        config: &DeploymentConfig,
    ) -> Vec<String> {
        let mut errors = PermissionProfilesUnchangedCheck
            .check_with_config(installed, updated, config, platform)
            .await
            .unwrap()
            .errors;
        errors.extend(
            FrozenResourcesUnchangedCheck { platform }
                .check_with_config(installed, updated, config, platform)
                .await
                .unwrap()
                .errors,
        );
        errors
    }

    /// The shape that blocked a real deployment: a workload that keeps several other secrets
    /// when one is removed. The read grant keeps its id and its body shrinks.
    #[tokio::test]
    async fn removing_one_of_eight_secrets_is_not_a_setup_change_but_swapping_one_is() {
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let mut removed = stack_with_secrets(8);
            removed.inputs.remove(3);
            let (installed, updated, config) =
                prepared_pair(platform, stack_with_secrets(8), removed).await;
            let errors = setup_check_errors(platform, &installed, &updated, &config).await;
            assert!(errors.is_empty(), "{platform:?}: {errors:?}");

            // One removed and a new one added: the grant gains a resource.
            let mut swapped = stack_with_secrets(8);
            swapped.inputs.remove(3);
            let mut added = swapped.inputs[0].clone();
            added.id = "newKey".to_string();
            added.env[0].name = "NEW_KEY".to_string();
            swapped.inputs.push(added);
            let (installed, updated, config) =
                prepared_pair(platform, stack_with_secrets(8), swapped).await;
            let errors = setup_check_errors(platform, &installed, &updated, &config).await;
            assert!(!errors.is_empty(), "{platform:?}");
        }
    }

    /// Another profile with a stack-wide vault grant is denied the slots it does not map.
    /// Removing a slot shrinks that deny, which is a widening: it needs setup.
    #[tokio::test]
    async fn a_shrinking_deny_of_another_profile_still_needs_setup() {
        let platform = Platform::Aws;
        let with_other = |count: usize| {
            let mut stack = stack_with_secrets(count);
            let (id, resource) = (
                "other".to_string(),
                deployer_secret_container("other", "other"),
            );
            stack.resources.insert(id, resource);
            stack.permissions.profiles.insert(
                "other".to_string(),
                PermissionProfile::new().global(["vault/data-read"]),
            );
            stack
        };
        let mut removed = with_other(3);
        removed.inputs.remove(1);
        let (installed, updated, config) = prepared_pair(platform, with_other(3), removed).await;
        let errors = setup_check_errors(platform, &installed, &updated, &config).await;
        assert!(
            errors.iter().any(|error| error.contains("'other'")),
            "{errors:?}"
        );
    }

    #[tokio::test]
    async fn dropping_a_deployer_secret_input_is_not_a_setup_change() {
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let (installed, updated, config) = prepared_with_and_without_the_input(platform).await;
            // The installed vault stays in the target for the install, only its grant goes.
            assert!(
                updated.resources.contains_key(DEPLOYER_SECRETS_VAULT_ID),
                "{platform:?}"
            );
            for result in [
                PermissionProfilesUnchangedCheck
                    .check_with_config(&installed, &updated, &config, platform)
                    .await
                    .unwrap(),
                FrozenResourcesUnchangedCheck { platform }
                    .check_with_config(&installed, &updated, &config, platform)
                    .await
                    .unwrap(),
            ] {
                assert!(
                    result.errors.is_empty(),
                    "{platform:?}: {:?}",
                    result.errors
                );
            }
        }
    }

    /// After a release dropped its secret input and setup later removed the grant and the vault,
    /// the next release neither pauses nor brings the vault or the grant back, and what
    /// registration prepares from the setup equals what the update prepares from its state.
    #[tokio::test]
    async fn a_removed_secret_input_stays_removed_after_setup_removed_its_vault() {
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let (installed, _narrowed, config) =
                prepared_with_and_without_the_input(platform).await;
            let mut release = deployer_secret_stack(&[("api", "api")], &["api"]);
            release.inputs.clear();
            let prepare = |state: StackState| {
                let (release, config) = (release.clone(), config.clone());
                async move {
                    let stack = DeployerSecretsVaultMutation
                        .mutate(release, &state, &config)
                        .await
                        .unwrap();
                    ServiceAccountMutation
                        .mutate(stack, &state, &config)
                        .await
                        .unwrap()
                }
            };
            // What registration prepares: no state, no inputs.
            let registered = prepare(StackState::new(platform)).await;
            // The state after setup: the account is imported, the vault is gone.
            let mut after_setup = StackState::new(platform);
            let account = &registered.resources["api-sa"];
            let mut resource = StackResourceState::new_pending(
                account.config.resource_type().to_string(),
                account.config.clone(),
                Some(account.lifecycle),
                account.dependencies.clone(),
            );
            resource.status = alien_core::ResourceStatus::Running;
            after_setup.resources.insert("api-sa".to_string(), resource);
            let next = prepare(after_setup).await;

            assert!(
                !next.resources.contains_key(DEPLOYER_SECRETS_VAULT_ID),
                "{platform:?}"
            );
            assert_eq!(registered.setup_update_digest(), next.setup_update_digest());
            for result in [
                PermissionProfilesUnchangedCheck
                    .check_with_config(&registered, &next, &config, platform)
                    .await
                    .unwrap(),
                FrozenResourcesUnchangedCheck { platform }
                    .check_with_config(&registered, &next, &config, platform)
                    .await
                    .unwrap(),
            ] {
                assert!(result.success, "{platform:?}: {:?}", result.errors);
                assert!(
                    result.warnings.is_empty(),
                    "{platform:?}: {:?}",
                    result.warnings
                );
            }
            // Putting the input back needs a vault and a grant setup has not made.
            let readded = FrozenResourcesUnchangedCheck { platform }
                .check_with_config(&next, &installed, &config, platform)
                .await
                .unwrap();
            assert!(!readded.success, "{platform:?}");
        }
    }

    #[tokio::test]
    async fn installed_vault_does_not_turn_stored_only_mappings_into_slots() {
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            for mut stack in [
                deployer_secret_stack(&[("api", "shared"), ("web", "shared")], &["api"]),
                secret_daemon_stack(),
            ] {
                stack.inputs[0]
                    .provided_by
                    .push(StackInputProvider::Developer);
                let unrelated = deployer_secret_stack(&[("other", "other-profile")], &["other"]);
                let mut native = unrelated.inputs[0].clone();
                native.id = "nativeKey".to_string();
                stack.inputs.push(native);
                stack.resources.extend(unrelated.resources);
                stack
                    .permissions
                    .profiles
                    .extend(unrelated.permissions.profiles);
                let mut config = deployer_secret_config();
                config.stored_secret_input_ids = Some(vec!["apiKey".to_string()]);
                let mut state = StackState::new(platform);
                let setup = DeployerSecretsVaultMutation
                    .mutate(stack.clone(), &state, &config)
                    .await
                    .unwrap();
                let setup = ServiceAccountMutation
                    .mutate(setup, &state, &config)
                    .await
                    .unwrap();
                for (id, entry) in &setup.resources {
                    if entry.lifecycle == ResourceLifecycle::Frozen {
                        state.resources.insert(
                            id.clone(),
                            StackResourceState::new_pending(
                                entry.config.resource_type().to_string(),
                                entry.config.clone(),
                                Some(entry.lifecycle),
                                entry.dependencies.clone(),
                            ),
                        );
                    }
                }
                assert!(state.resources.contains_key(DEPLOYER_SECRETS_VAULT_ID));
                let updated = DeployerSecretsVaultMutation
                    .mutate(stack.clone(), &state, &config)
                    .await
                    .expect("stored-only mappings keep their existing delivery rules");
                let updated = ServiceAccountMutation
                    .mutate(updated, &state, &config)
                    .await
                    .unwrap();
                assert_eq!(updated.permissions.profiles, setup.permissions.profiles);
                let compatibility = FrozenResourcesUnchangedCheck { platform }
                    .check_with_config(&setup, &updated, &config, platform)
                    .await
                    .unwrap();
                assert!(
                    compatibility.errors.is_empty(),
                    "{:?}",
                    compatibility.errors
                );
                config.stored_secret_input_ids = Some(vec![]);
                assert!(
                    DeployerSecretsVaultMutation
                        .mutate(stack, &state, &config)
                        .await
                        .is_err(),
                    "actual native delivery still requires valid workload identities and mappings"
                );
            }
        }
    }

    /// A deployment installed before deployer secrets were vault-native still
    /// delivers the value it stored, so its workload's setup-owned profile
    /// must not gain a vault read grant on the next update: the profile
    /// compatibility check would refuse that update until setup reran. Once
    /// the stored value is gone the slot is read from the vault and granted.
    #[tokio::test]
    async fn a_slot_with_a_stored_value_is_not_granted_until_it_is_vault_native() {
        let state = StackState::new(Platform::Aws);
        let stack = deployer_secret_stack(&[("api", "api-profile")], &["api"]);
        let mut legacy = deployer_secret_config();
        legacy.input_values.insert(
            "apiKey".to_string(),
            serde_json::json!("stored-before-slots"),
        );

        let updated = DeployerSecretsVaultMutation
            .mutate(stack.clone(), &state, &legacy)
            .await
            .expect("a stored deployer secret value prepares");
        assert!(deployer_secrets_read_set(&updated, "api-profile").is_none());
        assert_eq!(
            updated.permissions.profiles["api-profile"], stack.permissions.profiles["api-profile"],
            "the profile must stay as the earlier release installed it"
        );
        let compatibility = PermissionProfilesUnchangedCheck
            .check_with_config(&stack, &updated, &legacy, Platform::Aws)
            .await
            .expect("check runs");
        assert!(
            !compatibility
                .errors
                .iter()
                .any(|error| error.contains("api-profile")),
            "{:?}",
            compatibility.errors
        );

        let vault_native = DeployerSecretsVaultMutation
            .mutate(stack, &state, &deployer_secret_config())
            .await
            .expect("an empty slot prepares");
        assert!(deployer_secrets_read_set(&vault_native, "api-profile").is_some());
    }

    #[tokio::test]
    async fn test_does_not_add_duplicate_vault() {
        // Create a stack that already has a secrets vault
        let vault = Vault::new("secrets".to_string()).build();
        let mut resources = IndexMap::new();
        resources.insert(
            "secrets".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(vault),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let stack = Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources,
            permissions: PermissionsConfig {
                profiles: IndexMap::new(),
                management: ManagementPermissions::Auto,
            },
            supported_platforms: None,
            inputs: vec![],
        };

        let stack_state = StackState::new(Platform::Aws);
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        let mutation = SecretsVaultMutation;

        // Mutation should always run (returns true)
        assert!(mutation.should_run(&stack, &stack_state, &config));

        // But when it runs, it should not add a duplicate vault
        let result_stack = mutation.mutate(stack, &stack_state, &config).await.unwrap();

        // Should still have exactly one vault
        assert_eq!(result_stack.resources.len(), 1);
        assert!(result_stack.resources.contains_key("secrets"));
    }

    #[tokio::test]
    async fn test_supports_mixed_functions_and_containers() {
        let worker = Worker::new("api".to_string())
            .code(WorkerCode::Image {
                image: "test:latest".to_string(),
            })
            .permissions("api-profile".to_string())
            .build();

        let container = Container::new("worker".to_string())
            .code(ContainerCode::Image {
                image: "test:latest".to_string(),
            })
            .cpu(ResourceSpec {
                min: "1".to_string(),
                desired: "1".to_string(),
            })
            .memory(ResourceSpec {
                min: "1Gi".to_string(),
                desired: "1Gi".to_string(),
            })
            .port(8080)
            .permissions("worker-profile".to_string())
            .build();

        let mut resources = IndexMap::new();
        resources.insert(
            "api".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(worker),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        resources.insert(
            "worker".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(container),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let mut profiles = IndexMap::new();
        profiles.insert("api-profile".to_string(), PermissionProfile::new());
        profiles.insert("worker-profile".to_string(), PermissionProfile::new());

        let stack = Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources,
            permissions: PermissionsConfig {
                profiles,
                management: ManagementPermissions::Auto,
            },
            supported_platforms: None,
            inputs: vec![],
        };

        let stack_state = StackState::new(Platform::Aws);
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        let mutation = SecretsVaultMutation;
        let result_stack = mutation.mutate(stack, &stack_state, &config).await.unwrap();

        // Only the Worker wrapper consumes vault pointers.
        let worker = result_stack
            .resources
            .get("api")
            .unwrap()
            .config
            .downcast_ref::<Worker>()
            .unwrap();
        assert!(worker.links.iter().any(|link| link.id() == "secrets"));

        let container = result_stack
            .resources
            .get("worker")
            .unwrap()
            .config
            .downcast_ref::<Container>()
            .unwrap();
        assert!(container.links.iter().all(|link| link.id() != "secrets"));

        let api_profile = result_stack
            .permissions
            .profiles
            .get("api-profile")
            .unwrap();
        assert!(api_profile
            .0
            .get("secrets")
            .expect("Worker vault grant")
            .iter()
            .any(|permission| permission.id() == "vault/data-read"));
        let container_profile = result_stack
            .permissions
            .profiles
            .get("worker-profile")
            .unwrap();
        assert!(!container_profile.0.contains_key("secrets"));
    }

    #[tokio::test]
    async fn test_adds_vault_data_permissions_to_management() {
        let worker = Worker::new("test-worker".to_string())
            .code(WorkerCode::Image {
                image: "test:latest".to_string(),
            })
            .permissions("test-profile".to_string())
            .build();

        let mut resources = IndexMap::new();
        resources.insert(
            "test-worker".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(worker),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        resources.insert("management".to_string(), remote_stack_management_entry());

        let mut profiles = IndexMap::new();
        profiles.insert("test-profile".to_string(), PermissionProfile::new());

        let stack = Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources,
            permissions: PermissionsConfig {
                profiles,
                management: ManagementPermissions::Auto,
            },
            supported_platforms: None,
            inputs: vec![],
        };

        let stack_state = StackState::new(Platform::Aws);
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        let mutation = SecretsVaultMutation;
        let result_stack = mutation.mutate(stack, &stack_state, &config).await.unwrap();

        // Check that management profile has vault data permissions scoped to the secrets vault.
        match result_stack.permissions.management {
            ManagementPermissions::Extend(profile) => {
                assert!(
                    profile.0.get("*").map_or(true, |permissions| !permissions
                        .iter()
                        .any(|p| p.id() == "vault/data-write")),
                    "Management profile should not have global vault/data-write"
                );
                let vault_permissions = profile.0.get("secrets").unwrap();
                assert!(
                    !vault_permissions
                        .iter()
                        .any(|p| p.id() == "vault/data-read"),
                    "On AWS management writes the secrets vault but must not read it"
                );
                assert!(
                    vault_permissions
                        .iter()
                        .any(|p| p.id() == "vault/data-write"),
                    "Management profile should have vault/data-write for secrets vault"
                );
                assert!(
                    profile.0.get("alien-vault").is_none(),
                    "Management profile should not get vault/data-write for user vaults by default"
                );
            }
            _ => panic!("Expected Extend management permissions"),
        }
    }

    /// The secrets vault usually arrives with a later release's first worker. In an automatic
    /// install the runtime applies that release as the management identity, which cannot attach
    /// a vault-scoped policy to its own role, so approved setup must already cover the vault.
    #[tokio::test]
    async fn automatic_setup_covers_a_later_secrets_vault_with_the_installed_grant() {
        let worker = Worker::new("later-worker".to_string())
            .code(WorkerCode::Image {
                image: "test:latest".to_string(),
            })
            .permissions("test-profile".to_string())
            .build();
        let mut profiles = IndexMap::new();
        profiles.insert("test-profile".to_string(), PermissionProfile::new());
        let mut resources = IndexMap::new();
        resources.insert("management".to_string(), remote_stack_management_entry());
        let initial = Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources: resources.clone(),
            permissions: PermissionsConfig {
                profiles: profiles.clone(),
                management: ManagementPermissions::Auto,
            },
            supported_platforms: None,
            inputs: vec![],
        };
        resources.insert(
            "later-worker".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(worker),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        let later = Stack {
            resources,
            ..initial.clone()
        };

        let stack_state = StackState::new(Platform::Aws);
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings {
                setup_management: alien_core::SetupManagement::Automatic,
                ..StackSettings::default()
            })
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();

        let mut installed_grant = None;
        for stack in [initial, later] {
            let stack = if SecretsVaultMutation.should_run(&stack, &stack_state, &config) {
                SecretsVaultMutation
                    .mutate(stack, &stack_state, &config)
                    .await
                    .expect("secrets vault mutation")
            } else {
                stack
            };
            let prepared = crate::mutations::ManagementPermissionProfileMutation
                .mutate(stack, &stack_state, &config)
                .await
                .expect("management profile");
            let profile = prepared
                .management()
                .profile()
                .expect("automatic management grant")
                .clone();
            for id in ["vault/stack-secrets-data", "vault/protect-deployer-secrets"] {
                assert!(
                    profile.0["*"].iter().any(|grant| grant.id() == id),
                    "approved setup installs stack-wide {id}"
                );
            }
            assert!(
                profile.0.get(SECRETS_VAULT_ID).is_none(),
                "no vault-scoped management grant for the runtime to apply: {profile:?}"
            );
            if let Some(installed) = &installed_grant {
                assert_eq!(
                    installed, &profile.0["*"],
                    "a later worker needs no new grant"
                );
            }
            installed_grant = Some(profile.0["*"].clone());
        }
    }

    #[tokio::test]
    async fn test_preserves_explicit_global_vault_data_write_and_adds_secrets_scope() {
        let user_vault = Vault::new("alien-vault".to_string()).build();
        let mut resources = IndexMap::new();
        resources.insert(
            "alien-vault".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(user_vault),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        resources.insert("management".to_string(), remote_stack_management_entry());

        let stack = Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources,
            permissions: PermissionsConfig {
                profiles: IndexMap::new(),
                management: ManagementPermissions::Extend(
                    PermissionProfile::new().global(["vault/data-write", "storage/heartbeat"]),
                ),
            },
            supported_platforms: None,
            inputs: vec![],
        };

        let stack_state = StackState::new(Platform::Aws);
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        let mutation = SecretsVaultMutation;
        let result_stack = mutation.mutate(stack, &stack_state, &config).await.unwrap();

        match result_stack.permissions.management {
            ManagementPermissions::Extend(profile) => {
                let global_permissions = profile.0.get("*").unwrap();
                assert!(
                    global_permissions
                        .iter()
                        .any(|p| p.id() == "storage/heartbeat"),
                    "Unrelated global permissions should be preserved"
                );
                assert!(
                    global_permissions
                        .iter()
                        .any(|p| p.id() == "vault/data-write"),
                    "Explicit global vault/data-write should be preserved"
                );
                assert!(
                    !profile
                        .0
                        .get("secrets")
                        .unwrap()
                        .iter()
                        .any(|p| p.id() == "vault/data-read"),
                    "On AWS vault/data-read must not be added to the secrets vault resource"
                );
                assert!(
                    profile
                        .0
                        .get("secrets")
                        .unwrap()
                        .iter()
                        .any(|p| p.id() == "vault/data-write"),
                    "vault/data-write should be added to the secrets vault resource"
                );
                assert!(
                    profile.0.get("alien-vault").is_none(),
                    "user vaults should not receive resource-specific management vault/data-write by default"
                );
            }
            _ => panic!("Expected Extend management permissions"),
        }
    }

    #[tokio::test]
    async fn test_respects_override_management_permissions() {
        let worker = Worker::new("test-worker".to_string())
            .code(WorkerCode::Image {
                image: "test:latest".to_string(),
            })
            .permissions("test-profile".to_string())
            .build();

        let mut resources = IndexMap::new();
        resources.insert(
            "test-worker".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(worker),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let mut profiles = IndexMap::new();
        profiles.insert("test-profile".to_string(), PermissionProfile::new());

        // Create an override management profile without vault/data-write
        let override_profile = PermissionProfile::new().global(["storage/management"]);

        let stack = Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources,
            permissions: PermissionsConfig {
                profiles,
                management: ManagementPermissions::Override(override_profile.clone()),
            },
            supported_platforms: None,
            inputs: vec![],
        };

        let stack_state = StackState::new(Platform::Aws);
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        let mutation = SecretsVaultMutation;
        let result_stack = mutation.mutate(stack, &stack_state, &config).await.unwrap();

        // Check that override profile is unchanged (no vault/data-write added)
        match result_stack.permissions.management {
            ManagementPermissions::Override(profile) => {
                let global_permissions = profile.0.get("*").unwrap();
                assert_eq!(global_permissions.len(), 1);
                assert!(
                    global_permissions
                        .iter()
                        .any(|p| p.id() == "storage/management"),
                    "Override profile should keep original permissions"
                );
                assert!(
                    !global_permissions
                        .iter()
                        .any(|p| p.id() == "vault/data-write"),
                    "Override profile should not have vault/data-write added"
                );
            }
            _ => panic!("Expected Override management permissions"),
        }
    }

    #[tokio::test]
    async fn test_skips_management_permissions_without_remote_stack_management() {
        let worker = Worker::new("test-worker".to_string())
            .code(WorkerCode::Image {
                image: "test:latest".to_string(),
            })
            .permissions("test-profile".to_string())
            .build();

        let mut resources = IndexMap::new();
        resources.insert(
            "test-worker".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(worker),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let mut profiles = IndexMap::new();
        profiles.insert("test-profile".to_string(), PermissionProfile::new());

        let stack = Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources,
            permissions: PermissionsConfig {
                profiles,
                management: ManagementPermissions::Auto,
            },
            supported_platforms: None,
            inputs: vec![],
        };

        let stack_state = StackState::new(Platform::Local);
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        let mutation = SecretsVaultMutation;
        let result_stack = mutation.mutate(stack, &stack_state, &config).await.unwrap();

        assert!(result_stack.resources.contains_key("secrets"));
        assert!(
            matches!(
                result_stack.permissions.management,
                ManagementPermissions::Auto
            ),
            "Local stacks without remote stack management should not get resource-scoped management permissions"
        );
    }
    #[tokio::test]
    async fn aks_database_setup_vault_does_not_grant_kubernetes_secret_reads() {
        let state = StackState::new(Platform::Kubernetes);
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .base_platform(Platform::Azure)
            .build();
        let stack = Stack::new("database".to_string())
            .add(
                Postgres::new("database".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .add(
                Worker::new("api".to_string())
                    .code(alien_core::WorkerCode::Image {
                        image: "example.test/api:1".to_string(),
                    })
                    .permissions("default".to_string())
                    .build(),
                ResourceLifecycle::Live,
            )
            .add(
                ComputeCluster::new("pool".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .add(
                RemoteStackManagement::new("remote-stack-management".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        assert!(SecretsVaultMutation.should_run(&stack, &state, &config));
        let prepared = crate::runner::PreflightRunner::new()
            .apply_mutations(stack, &state, &config)
            .await
            .unwrap();
        assert_eq!(
            prepared.resources["secrets"].lifecycle,
            ResourceLifecycle::Frozen
        );
        assert!(prepared.resources["database"]
            .dependencies
            .contains(&ResourceRef::new(Vault::RESOURCE_TYPE, "secrets")));
        assert!(!prepared.resources["pool"]
            .dependencies
            .contains(&ResourceRef::new(Vault::RESOURCE_TYPE, "secrets")));
        assert!(prepared.resources["api"]
            .config
            .downcast_ref::<Worker>()
            .unwrap()
            .links
            .iter()
            .all(|link| link.id() != "secrets"));
        let ManagementPermissions::Extend(profile) = &prepared.permissions.management else {
            panic!("management profile")
        };
        let permissions = profile.0.get("secrets").unwrap();
        assert!(permissions
            .iter()
            .any(|permission| permission.id() == "vault/data-write"));
        assert!(!permissions
            .iter()
            .any(|permission| permission.id() == "vault/data-read"));
    }

    #[test]
    fn pure_kubernetes_database_does_not_inject_cloud_vault() {
        let stack = Stack::new("database".to_string())
            .add(
                Postgres::new("database".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(empty_env_snapshot())
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build();
        assert!(!SecretsVaultMutation.should_run(
            &stack,
            &StackState::new(Platform::Kubernetes),
            &config
        ));
    }
    #[tokio::test]
    async fn azure_postgres_data_access_never_grants_shared_vault_reads() {
        for platform in [Platform::Azure, Platform::Kubernetes] {
            let mut stack = Stack::new("database".to_string())
                .add(
                    Postgres::new("database".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .add(
                    Postgres::new("other".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .build();
            for (name, resource, permission) in [
                ("database-client", "database", "postgres/data-access"),
                ("all-databases", "*", "postgres/data-access"),
                ("observer", "database", "postgres/heartbeat"),
                ("unrelated", "missing", "postgres/data-access"),
                ("database-admin", "database", "postgres/management"),
            ] {
                let mut profile = PermissionProfile::new();
                profile.0.insert(
                    resource.to_string(),
                    vec![PermissionSetReference::from_name(permission)],
                );
                stack.permissions.profiles.insert(name.to_string(), profile);
            }
            let config = DeploymentConfig::builder()
                .stack_settings(StackSettings::default())
                .environment_variables(empty_env_snapshot())
                .external_bindings(ExternalBindings::default())
                .allow_frozen_changes(false)
                .base_platform(Platform::Azure)
                .build();
            let state = StackState::new(platform);
            let prepared = SecretsVaultMutation
                .mutate(stack, &state, &config)
                .await
                .unwrap();
            let repeated = SecretsVaultMutation
                .mutate(prepared, &state, &config)
                .await
                .unwrap();
            for name in [
                "database-client",
                "all-databases",
                "observer",
                "unrelated",
                "database-admin",
            ] {
                let count = repeated.permissions.profiles[name]
                    .0
                    .get("secrets")
                    .into_iter()
                    .flatten()
                    .filter(|permission| permission.id() == "vault/data-read")
                    .count();
                assert_eq!(count, 0, "profile {name}, platform {platform:?}");
            }
            let ManagementPermissions::Auto = repeated.permissions.management else {
                panic!("database-client access must not change management grants without remote management");
            };
        }
    }

    /// A GCP or Azure setup installed before management stopped reading the secrets vault
    /// granted it `vault/data-read` there. Dropping that grant only narrows the identity, so a
    /// release update runs without a setup rerun; adding it back would need setup again.
    #[tokio::test]
    async fn dropping_the_management_secrets_read_on_gcp_and_azure_needs_no_setup() {
        for platform in [Platform::Gcp, Platform::Azure] {
            let stack = Stack::new("secrets-read".to_string())
                .add(
                    Worker::new("api".to_string())
                        .code(WorkerCode::Image {
                            image: "test:latest".to_string(),
                        })
                        .permissions("execution".to_string())
                        .build(),
                    ResourceLifecycle::Live,
                )
                .add(
                    RemoteStackManagement::new("remote-stack-management".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .permission(
                    "execution",
                    PermissionProfile::new().resource(SECRETS_VAULT_ID, ["vault/data-read"]),
                )
                .build();
            let config = DeploymentConfig::builder()
                .stack_settings(StackSettings::default())
                .environment_variables(empty_env_snapshot())
                .allow_frozen_changes(false)
                .external_bindings(ExternalBindings::default())
                .build();
            let prepared = crate::runner::PreflightRunner::new()
                .apply_mutations(stack, &StackState::new(platform), &config)
                .await
                .unwrap();
            let ManagementPermissions::Extend(profile) = &prepared.permissions.management else {
                panic!("{platform:?}: management profile")
            };
            let grants = &profile.0[SECRETS_VAULT_ID];
            assert!(
                grants.iter().all(|grant| grant.id() != "vault/data-read"),
                "{platform:?}: management must not read the secrets vault: {grants:?}"
            );
            assert!(grants.iter().any(|grant| grant.id() == "vault/data-write"));
            assert!(
                prepared.permissions.profiles["execution"].0[SECRETS_VAULT_ID]
                    .iter()
                    .any(|grant| grant.id() == "vault/data-read")
            );

            let mut installed = prepared.clone();
            let ManagementPermissions::Extend(profile) = &mut installed.permissions.management
            else {
                unreachable!("checked above")
            };
            profile
                .0
                .get_mut(SECRETS_VAULT_ID)
                .unwrap()
                .push(PermissionSetReference::from_name("vault/data-read"));

            let narrowed = PermissionProfilesUnchangedCheck
                .check_with_config(&installed, &prepared, &config, platform)
                .await
                .unwrap();
            assert!(
                narrowed.errors.is_empty(),
                "{platform:?}: {:?}",
                narrowed.errors
            );
            let widened = PermissionProfilesUnchangedCheck
                .check_with_config(&prepared, &installed, &config, platform)
                .await
                .unwrap();
            assert!(
                !widened.errors.is_empty(),
                "{platform:?}: a new read needs setup"
            );
        }
    }

    /// A protected Azure install with a shared vault is set up like any other: the signing vault
    /// is in a group of its own, so management's writes to this vault cannot reach it.
    #[tokio::test]
    async fn a_protected_azure_install_that_needs_a_vault_is_accepted() {
        let stack = || {
            Stack::new("secrets-write".to_string())
                .add(
                    Worker::new("api".to_string())
                        .code(WorkerCode::Image {
                            image: "test:latest".to_string(),
                        })
                        .permissions("execution".to_string())
                        .build(),
                    ResourceLifecycle::Live,
                )
                .add(
                    RemoteStackManagement::new("remote-stack-management".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .permission(
                    "execution",
                    PermissionProfile::new().resource(SECRETS_VAULT_ID, ["vault/data-read"]),
                )
                .build()
        };
        let config = |protected: bool| {
            DeploymentConfig::builder()
                .stack_settings(StackSettings {
                    signing: protected.then(|| alien_core::StackSigning {
                        fingerprint: "SHA256:00".to_string(),
                        channel: "production".to_string(),
                    }),
                    ..StackSettings::default()
                })
                .environment_variables(empty_env_snapshot())
                .allow_frozen_changes(false)
                .external_bindings(ExternalBindings::default())
                .build()
        };
        for (platform, protected) in [
            (Platform::Azure, false),
            (Platform::Azure, true),
            (Platform::Aws, true),
            (Platform::Gcp, true),
        ] {
            crate::runner::PreflightRunner::new()
                .apply_mutations(stack(), &StackState::new(platform), &config(protected))
                .await
                .unwrap_or_else(|error| panic!("{platform:?} protected={protected}: {error}"));
        }
    }
}
