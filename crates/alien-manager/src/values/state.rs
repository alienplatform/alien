//! Keeps held values out of the state handed to a control plane.
//!
//! Resource configs in a deployment's state carry the environment the
//! workloads run with. Values this manager holds, whether they are variables
//! or stack inputs mapped to variables, are replaced there by a marker when
//! state is saved, and put back when it is loaded to run a step.

use alien_core::{EnvironmentVariable, EnvironmentVariableType, Stack, StackState};

use super::generated::with_generated_inputs;
use super::hydrate::{hydrate_held_values, replace_overlapping};
use super::{StoredValue, ValueKind, ValueScope, ValueStore};
use crate::auth::Subject;
use crate::config::ManagerConfig;
use crate::error::{ErrorData, Result};
use crate::traits::deployment_store::DeploymentRecord;
use crate::traits::ReleaseStore;

/// The environment variables a deployment gets from values this manager holds.
#[derive(Default)]
pub struct HeldValues {
    /// `None` when the manager holds no values: nothing is redacted or restored.
    scope: Option<String>,
    /// Name and value of each variable that comes from a held value.
    variables: Vec<(String, String)>,
    /// Name and digest of each variable to redact when its value is found in
    /// state, including values served before and since changed or deleted.
    planned: Vec<(String, String)>,
    /// Slot and text of each held input whose variables could not be found
    /// because the stack that maps them is gone: redacted wherever the text
    /// appears as a variable's whole value.
    by_content: Vec<(String, String)>,
}

impl std::fmt::Debug for HeldValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self
            .variables
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        f.debug_struct("HeldValues")
            .field("scope", &self.scope)
            .field("variables", &names)
            .field("values", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl HeldValues {
    /// What a step that loaded `held` (the deployment with its values filled
    /// in) runs with. The step keeps these through its checkpoints, so a value
    /// changed on the manager while the step runs is still kept out of the
    /// state the step saves. Each variable's digest is added to the history
    /// of served values, see [`ValueStore::record_served`].
    pub async fn of_step(
        values: Option<&ValueStore>,
        config: &ManagerConfig,
        deployment: &DeploymentRecord,
        held: &DeploymentRecord,
        stack: Option<&Stack>,
    ) -> Result<Self> {
        let Some(values) = values else {
            return Ok(Self::default());
        };
        let scope = scope_of(deployment)?;
        let planned = planned_env_digests(deployment);
        let variables = held_variables(
            config,
            deployment,
            held,
            stack,
            &planned
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>(),
        )?;
        let served = variables
            .iter()
            .map(|(name, value)| {
                alien_deployment::value_digest(&scope, &format!("env:{name}"), value)
                    .map(|digest| (name.clone(), digest))
                    .map_err(|e| ErrorData::internal(e.message))
            })
            .collect::<Result<Vec<_>>>()?;
        values
            .record_served(&ValueScope::deployment(&deployment.id)?, &served)
            .await?;
        Ok(Self {
            scope: Some(scope),
            variables,
            planned,
            by_content: Vec::new(),
        })
    }

    /// What this manager holds for `deployment` now, for the `reported` state
    /// that a runner or an operator sends after running a step this manager
    /// did not watch. A variable whose value changed since the step loaded it
    /// is still found by the digest the sender planned it with. Without a
    /// reported stack state there is nothing to redact.
    ///
    /// When the deployment's release is gone, the stack that maps held inputs
    /// to variables is gone with it: only held variables are covered then, so
    /// that a report can still be saved and a deletion can still finish.
    pub async fn current(
        values: Option<&ValueStore>,
        config: &ManagerConfig,
        release_store: &dyn ReleaseStore,
        deployment: &DeploymentRecord,
        reported: Option<&StackState>,
    ) -> Result<Self> {
        let (Some(values), Some(_)) = (values, reported) else {
            return Ok(Self::default());
        };
        let scope = ValueScope::deployment(&deployment.id)?;
        let stored = values.list(&scope).await?;
        let mut planned = planned_env_digests(deployment);
        planned.extend(values.served(&scope).await?);
        if stored.is_empty() && planned.is_empty() {
            return Ok(Self::default());
        }
        let held = with_stored_values(deployment, &stored);
        let has_inputs = stored.iter().any(|value| value.slot.input_id().is_some());
        let stack = if has_inputs {
            release_stack(release_store, deployment).await?
        } else {
            None
        };
        let by_content = match (&stack, has_inputs) {
            (None, true) => {
                tracing::warn!(
                    deployment_id = %deployment.id,
                    "The release of the deployment is missing, so stack inputs cannot be mapped to variables; redacting held input values by their content"
                );
                held_input_texts(&stored)
            }
            _ => Vec::new(),
        };
        let slots = stored
            .iter()
            .filter_map(|value| value.slot.env_name().map(str::to_string))
            .chain(planned.iter().map(|(name, _)| name.clone()))
            .collect::<Vec<_>>();
        Ok(Self {
            scope: Some(scope.as_str().to_string()),
            variables: held_variables(config, deployment, &held, stack.as_ref(), &slots)?,
            planned,
            by_content,
        })
    }

    /// Replaces the held values in `stack_state` before it is saved.
    pub fn redact(&self, stack_state: Option<&mut StackState>) -> Result<()> {
        let (Some(scope), Some(stack_state)) = (&self.scope, stack_state) else {
            return Ok(());
        };
        alien_deployment::redact_planned_values(stack_state, scope, &self.planned).map_err(
            |e| ErrorData::internal(format!("Could not redact held values: {}", e.message)),
        )?;
        alien_deployment::redact_held_values(stack_state, scope, &self.variables).map_err(|e| {
            ErrorData::internal(format!("Could not redact held values: {}", e.message))
        })?;
        alien_deployment::redact_values_by_content(stack_state, scope, &self.by_content).map_err(
            |e| ErrorData::internal(format!("Could not redact held values: {}", e.message)),
        )
    }

    /// Puts the held values back into a saved `stack_state`.
    pub fn restore(&self, stack_state: Option<&mut StackState>) -> Result<()> {
        let (Some(scope), Some(stack_state)) = (&self.scope, stack_state) else {
            return Ok(());
        };
        alien_deployment::restore_held_values(stack_state, scope, &self.variables).map_err(|e| {
            ErrorData::internal(format!("Could not restore held values: {}", e.message))
        })
    }
}

/// The stack of the deployment's release, and the deployment with the values a step of it is
/// given; `None` when the release is gone. Built from the planned slots, not from every stored
/// value as `HeldValues::current` is, so a value the sender stopped planning can't make inputs
/// conflict. Like a step, it generates and stores a generated input that has no value yet.
pub async fn with_release_stack(
    values: Option<&ValueStore>,
    release_store: &dyn ReleaseStore,
    deployment: &DeploymentRecord,
) -> Result<Option<(Stack, DeploymentRecord)>> {
    let Some(stack) = release_stack(release_store, deployment).await? else {
        return Ok(None);
    };
    let held = hydrate_held_values(values, deployment).await?;
    let (held, _) = with_generated_inputs(values, Some(&stack), held).await?;
    let held = held.into_owned();
    Ok(Some((stack, held)))
}

/// The stack of the release a deployment runs or is moving to; `None` when
/// the release is gone.
async fn release_stack(
    release_store: &dyn ReleaseStore,
    deployment: &DeploymentRecord,
) -> Result<Option<Stack>> {
    if let (Some(stack), _) = crate::loops::deployment::supplied_release_stacks(deployment) {
        return Ok(Some(stack));
    }
    let Some(release_id) = deployment
        .desired_release_id
        .as_deref()
        .or(deployment.current_release_id.as_deref())
    else {
        return Ok(None);
    };
    let release = release_store
        .get_release(&Subject::system(), release_id)
        .await
        .map_err(|e| {
            ErrorData::internal(format!(
                "Could not load the stack of the release: {}",
                e.message
            ))
        })?;
    Ok(release.and_then(|release| release.stacks.get(&deployment.platform).cloned()))
}

/// The texts a held input's value takes as a variable: a string as it is,
/// anything else as JSON.
fn held_input_texts(stored: &[StoredValue]) -> Vec<(String, String)> {
    stored
        .iter()
        .filter(|value| value.slot.input_id().is_some())
        .filter_map(|value| {
            let text = match serde_json::from_str::<serde_json::Value>(&value.value).ok()? {
                serde_json::Value::String(text) => text,
                other => other.to_string(),
            };
            Some((value.slot.to_string(), text))
        })
        .collect()
}

fn scope_of(deployment: &DeploymentRecord) -> Result<String> {
    Ok(ValueScope::deployment(&deployment.id)?.as_str().to_string())
}

fn planned_env_digests(deployment: &DeploymentRecord) -> Vec<(String, String)> {
    deployment
        .deployment_config
        .iter()
        .flat_map(|config| &config.value_slots)
        .filter_map(|slot| {
            let name = slot.slot.strip_prefix("env:")?;
            Some((name.to_string(), slot.digest.clone()))
        })
        .collect()
}

/// The workloads the sender planned the held variable `name` for.
fn planned_targets(deployment: &DeploymentRecord, name: &str) -> Option<Vec<String>> {
    deployment
        .deployment_config
        .iter()
        .flat_map(|config| &config.value_slots)
        .find(|slot| slot.slot.strip_prefix("env:") == Some(name))
        .and_then(|slot| slot.targets.clone())
}

/// `deployment` with every value in `stored` filled in, without checking it
/// against what the sender planned.
fn with_stored_values(deployment: &DeploymentRecord, stored: &[StoredValue]) -> DeploymentRecord {
    let mut held = deployment.clone();
    let mut variables = Vec::new();
    for value in stored {
        if let Some(name) = value.slot.env_name() {
            variables.push(EnvironmentVariable {
                name: name.to_string(),
                value: value.value.clone(),
                var_type: match value.kind {
                    ValueKind::Plain => EnvironmentVariableType::Plain,
                    ValueKind::Secret => EnvironmentVariableType::Secret,
                },
                target_resources: planned_targets(deployment, name),
            });
        } else if let Some(id) = value.slot.input_id() {
            if let Ok(parsed) = serde_json::from_str(&value.value) {
                held.input_values.insert(id.to_string(), parsed);
            }
        }
    }
    replace_overlapping(
        held.user_environment_variables.get_or_insert_with(Vec::new),
        variables,
    );
    held
}

/// Stands in for the commands key when `held_variables` builds both
/// environments. It is the same on both sides, so it never shows up as a
/// difference.
const HELD_DIFF_COMMANDS_KEY: &str = "ax_cmds_held_variables_diff";

/// The variables in the environment built with `held`'s values and not in the
/// one built without them: whatever those values contribute, whether as
/// variables or through stack inputs mapped to variables. A variable named by
/// an `env:` slot in `env_slots` is always included, even when something else
/// in the environment gives it the same value: it is saved as a marker and
/// has to be put back.
fn held_variables(
    config: &ManagerConfig,
    deployment: &DeploymentRecord,
    held: &DeploymentRecord,
    stack: Option<&Stack>,
    env_slots: &[String],
) -> Result<Vec<(String, String)>> {
    let environment = |record: &DeploymentRecord| {
        crate::loops::deployment::deployment_environment_variables(
            config,
            record,
            stack,
            Some(HELD_DIFF_COMMANDS_KEY),
        )
        .map(|snapshot| snapshot.variables)
        .map_err(|e| {
            ErrorData::internal(format!(
                "Could not resolve the environment of '{}': {}",
                record.id, e.message
            ))
        })
    };
    let without = environment(deployment)?;
    Ok(environment(held)?
        .into_iter()
        .filter(|variable| env_slots.contains(&variable.name) || !without.contains(variable))
        .map(|variable| (variable.name, variable.value))
        .collect())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alien_bindings::providers::kv::local::LocalKv;
    use alien_core::{
        DeploymentConfig, EnvironmentVariablesSnapshot, Platform, Resource, ResourceLifecycle,
        ResourceStatus, StackResourceState, ValueSlotRef, Worker, WorkerCode,
    };
    use alien_error::AlienError;
    use async_trait::async_trait;
    use chrono::Utc;

    use super::*;
    use crate::auth::Subject;
    use crate::traits::release_store::{CreateReleaseParams, ReleaseRecord};
    use crate::values::cipher::fixtures::sealed_backend;

    const CANARY: &str = "canary-9d41c2";
    const INPUT_CANARY: &str = "input-canary-51e0";

    /// A release store for tests whose deployments carry their own stacks.
    struct NoReleases;

    #[async_trait]
    impl ReleaseStore for NoReleases {
        async fn create_release(
            &self,
            _: &Subject,
            _: CreateReleaseParams,
        ) -> std::result::Result<ReleaseRecord, AlienError> {
            unreachable!("the tests do not create releases")
        }
        async fn get_release(
            &self,
            _: &Subject,
            _: &str,
        ) -> std::result::Result<Option<ReleaseRecord>, AlienError> {
            Ok(None)
        }
        async fn get_latest_release(
            &self,
            _: &Subject,
        ) -> std::result::Result<Option<ReleaseRecord>, AlienError> {
            Ok(None)
        }
        async fn list_releases(
            &self,
            _: &Subject,
        ) -> std::result::Result<Vec<ReleaseRecord>, AlienError> {
            Ok(Vec::new())
        }
    }

    async fn store() -> (tempfile::TempDir, ValueStore) {
        alien_deployment::set_ephemeral_secrets_digest_key();
        let dir = tempfile::tempdir().unwrap();
        let kv = LocalKv::single_process(dir.path().join("kv"))
            .await
            .unwrap();
        (
            dir,
            ValueStore::new(Arc::new(sealed_backend(Arc::new(kv)).1)),
        )
    }

    async fn put(store: &ValueStore, deployment_id: &str, slot: &str, value: &str) -> String {
        store
            .put(
                &ValueScope::deployment(deployment_id).unwrap(),
                &slot.parse().unwrap(),
                ValueKind::Plain,
                value.to_string(),
            )
            .await
            .unwrap()
            .digest
    }

    /// A deployment of `dep_1` whose stack maps the input `endpoint` to the
    /// variable `ENDPOINT`.
    fn record(planned: Vec<ValueSlotRef>) -> DeploymentRecord {
        let input: alien_core::StackInputDefinition = serde_json::from_value(serde_json::json!({
            "id": "endpoint", "kind": "string", "providedBy": ["deployer"], "required": false,
            "label": "endpoint", "description": "endpoint", "env": [{"name": "ENDPOINT"}]
        }))
        .unwrap();
        let mut stack = alien_core::Stack::new("app".to_string()).build();
        stack.inputs = vec![input];
        let mut config = DeploymentConfig::builder()
            .deployment_name("dep".to_string())
            .stack_settings(Default::default())
            .input_values(Default::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: Vec::new(),
                hash: String::new(),
                created_at: String::new(),
            })
            .allow_frozen_changes(false)
            .external_bindings(Default::default())
            .build();
        config.value_slots = planned;
        DeploymentRecord {
            supplied_stacks: Some(crate::traits::deployment_store::SuppliedStacks {
                current: Some(stack.clone()),
                desired: Some(stack),
            }),
            id: "dep_1".to_string(),
            workspace_id: "workspace".to_string(),
            project_id: "project".to_string(),
            name: "dep".to_string(),
            deployment_group_id: "group".to_string(),
            platform: Platform::Aws,
            deployment_protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            base_platform: None,
            status: "running".to_string(),
            stack_settings: Some(Default::default()),
            stack_state: None,
            environment_info: None,
            runtime_metadata: None,
            current_release_id: Some("rel_1".to_string()),
            desired_release_id: None,
            configuration_revision: None,
            import_source: None,
            setup_method: None,
            setup_metadata: None,
            setup_target: None,
            setup_fingerprint: None,
            setup_drift_digest: None,
            setup_fingerprint_version: None,
            user_environment_variables: None,
            management_config: None,
            deployment_config: Some(config),
            deployment_token: None,
            input_values: Default::default(),
            retry_requested: false,
            locked_by: None,
            locked_at: None,
            created_at: Utc::now(),
            updated_at: None,
            error: None,
        }
    }

    fn slot_ref(slot: &str, digest: &str) -> ValueSlotRef {
        ValueSlotRef {
            slot: slot.to_string(),
            kind: EnvironmentVariableType::Plain,
            digest: digest.to_string(),
            env_name: None,
            targets: None,
        }
    }

    /// A running worker whose environment carries the held variable, the
    /// held input's variable and one value the manager does not hold.
    fn state_running_with(api_url: &str, endpoint: &str) -> StackState {
        let mut worker = Worker::new("api".to_string())
            .code(WorkerCode::Image {
                image: "test:latest".to_string(),
            })
            .permissions("default".to_string())
            .build();
        worker.environment = [
            ("API_URL".to_string(), api_url.to_string()),
            ("ENDPOINT".to_string(), endpoint.to_string()),
            ("KEPT".to_string(), "kept".to_string()),
        ]
        .into();
        let resource = Resource::new(worker);
        let mut state = StackState::new(Platform::Aws);
        state.resources.insert(
            "api".to_string(),
            StackResourceState {
                progress: None,
                display_name: None,
                description: None,
                resource_type: resource.resource_type().as_ref().to_string(),
                internal_state: None,
                status: ResourceStatus::Running,
                outputs: None,
                previous_config: Some(resource.clone()),
                config: resource,
                retry_attempt: 0,
                error: None,
                lifecycle: Some(ResourceLifecycle::Live),
                controller_platform: None,
                dependencies: Vec::new(),
                last_failed_state: None,
                remote_binding_params: None,
                external_binding: false,
                dependency_update_pending: false,
                requested_update_ran: None,
            },
        );
        state
    }

    fn saved_json(state: &StackState) -> String {
        serde_json::to_string(state).unwrap()
    }

    /// The deployment with the values a step loads, as the loop builds it.
    async fn held_record(store: &ValueStore, planned: &DeploymentRecord) -> DeploymentRecord {
        crate::values::hydrate_held_values(Some(store), planned)
            .await
            .unwrap()
            .into_owned()
    }

    /// A value that is still stored but no longer planned is not part of a step, so it can't
    /// make its inputs conflict.
    #[tokio::test]
    async fn the_release_stack_comes_with_the_planned_values_only() {
        let (_dir, store) = store().await;
        put(&store, "dep_1", "input:endpoint", "\"stale\"").await;
        let token = put(&store, "dep_1", "env:API_TOKEN", CANARY).await;
        let deployment = record(vec![slot_ref("env:API_TOKEN", &token)]);

        let (stack, held) = with_release_stack(Some(&store), &NoReleases, &deployment)
            .await
            .unwrap()
            .expect("the record carries its stacks");
        assert_eq!(stack.inputs.len(), 1);
        assert!(held.input_values.is_empty());
        let variables = held.user_environment_variables.unwrap();
        assert_eq!(variables.len(), 1);
        assert_eq!(variables[0].name, "API_TOKEN");
    }

    /// A held variable and a held input that set one name on separate workloads both stay
    /// out of the saved state, and a step gets each back where it was.
    #[tokio::test]
    async fn two_held_values_of_one_name_are_redacted_and_restored() {
        let (_dir, store) = store().await;
        let own = put(&store, "dep_1", "env:ENDPOINT", CANARY).await;
        let endpoint = put(
            &store,
            "dep_1",
            "input:endpoint",
            &format!("\"{INPUT_CANARY}\""),
        )
        .await;
        let mut own_ref = slot_ref("env:ENDPOINT", &own);
        own_ref.targets = Some(vec!["jobs".to_string()]);
        let mut deployment = record(vec![own_ref, slot_ref("input:endpoint", &endpoint)]);
        let stacks = deployment.supplied_stacks.as_mut().unwrap();
        for stack in [stacks.current.as_mut(), stacks.desired.as_mut()] {
            stack.unwrap().inputs[0].env[0].target_resources = Some(vec!["api".to_string()]);
        }
        let held = held_record(&store, &deployment).await;
        let config = ManagerConfig::default();
        let stack = deployment.supplied_stacks.as_ref().unwrap().current.clone();
        let running = state_running_with(CANARY, INPUT_CANARY);
        let step = HeldValues::of_step(Some(&store), &config, &deployment, &held, stack.as_ref())
            .await
            .unwrap();
        let reported = HeldValues::current(
            Some(&store),
            &config,
            &NoReleases,
            &deployment,
            Some(&running),
        )
        .await
        .unwrap();

        for held_values in [&step, &reported] {
            let mut saved = running.clone();
            let worker = saved.resources.get_mut("api").unwrap();
            let mut config = worker.config.downcast_ref::<Worker>().unwrap().clone();
            config
                .environment
                .insert("ENDPOINT".to_string(), INPUT_CANARY.to_string());
            worker.config = Resource::new(config);
            let whole = saved.clone();

            held_values.redact(Some(&mut saved)).unwrap();
            let json = serde_json::to_string(&saved.resources["api"].config).unwrap();
            assert!(!json.contains(INPUT_CANARY), "{json}");
            held_values.restore(Some(&mut saved)).unwrap();
            assert_eq!(saved.resources["api"].config, whole.resources["api"].config);
        }
    }

    #[tokio::test]
    async fn debug_output_of_held_values_has_no_value() {
        let (_dir, store) = store().await;
        let url = put(&store, "dep_1", "env:API_URL", CANARY).await;
        let endpoint = put(
            &store,
            "dep_1",
            "input:endpoint",
            &format!("\"{INPUT_CANARY}\""),
        )
        .await;
        let deployment = record(vec![
            slot_ref("env:API_URL", &url),
            slot_ref("input:endpoint", &endpoint),
        ]);
        let held = held_record(&store, &deployment).await;
        let config = ManagerConfig::default();
        let stack = deployment.supplied_stacks.as_ref().unwrap().current.clone();
        let step = HeldValues::of_step(Some(&store), &config, &deployment, &held, stack.as_ref())
            .await
            .unwrap();
        let without_stack = HeldValues::of_step(Some(&store), &config, &deployment, &held, None)
            .await
            .unwrap();

        for held_values in [&step, &without_stack] {
            let shown = format!("{held_values:?}");
            assert!(!shown.contains(CANARY), "{shown}");
            assert!(!shown.contains(INPUT_CANARY), "{shown}");
            let pretty = format!("{held_values:#?}");
            assert!(
                !pretty.contains(CANARY) && !pretty.contains(INPUT_CANARY),
                "{pretty}"
            );
        }
        assert!(format!("{step:?}").contains("API_URL"));
    }

    #[tokio::test]
    async fn saved_state_has_no_held_value_and_a_loaded_state_gets_it_back() {
        let (_dir, store) = store().await;
        let url = put(&store, "dep_1", "env:API_URL", CANARY).await;
        let endpoint = put(
            &store,
            "dep_1",
            "input:endpoint",
            &format!("\"{INPUT_CANARY}\""),
        )
        .await;
        let deployment = record(vec![
            slot_ref("env:API_URL", &url),
            slot_ref("input:endpoint", &endpoint),
        ]);
        let held = held_record(&store, &deployment).await;
        let config = ManagerConfig::default();
        let stack = deployment.supplied_stacks.as_ref().unwrap().current.clone();
        let step = HeldValues::of_step(Some(&store), &config, &deployment, &held, stack.as_ref())
            .await
            .unwrap();
        let mut state = state_running_with(CANARY, INPUT_CANARY);
        let original = serde_json::to_value(&state).unwrap();

        step.redact(Some(&mut state)).unwrap();
        let saved = saved_json(&state);
        assert!(!saved.contains(CANARY), "{saved}");
        assert!(
            !saved.contains(INPUT_CANARY),
            "a held input mapped to a variable reaches saved state: {saved}"
        );
        assert!(saved.contains("alien-held:"), "{saved}");
        assert!(
            saved.contains("kept"),
            "values the manager does not hold stay"
        );

        step.restore(Some(&mut state)).unwrap();
        assert_eq!(serde_json::to_value(&state).unwrap(), original);
    }

    #[tokio::test]
    async fn state_reported_by_a_runner_is_redacted_from_what_the_manager_holds() {
        let (_dir, store) = store().await;
        let url = put(&store, "dep_1", "env:API_URL", CANARY).await;
        put(
            &store,
            "dep_1",
            "input:endpoint",
            &format!("\"{INPUT_CANARY}\""),
        )
        .await;
        let deployment = record(vec![slot_ref("env:API_URL", &url)]);
        let mut state = state_running_with(CANARY, INPUT_CANARY);
        let original = serde_json::to_value(&state).unwrap();

        let current = HeldValues::current(
            Some(&store),
            &ManagerConfig::default(),
            &NoReleases,
            &deployment,
            Some(&state),
        )
        .await
        .unwrap();
        current.redact(Some(&mut state)).unwrap();
        let saved = saved_json(&state);
        assert!(!saved.contains(CANARY), "{saved}");
        assert!(!saved.contains(INPUT_CANARY), "{saved}");

        current.restore(Some(&mut state)).unwrap();
        assert_eq!(serde_json::to_value(&state).unwrap(), original);
    }

    #[tokio::test]
    async fn a_value_changed_while_the_step_ran_is_still_kept_out_of_saved_state() {
        let (_dir, store) = store().await;
        let url = put(&store, "dep_1", "env:API_URL", CANARY).await;
        let endpoint = put(
            &store,
            "dep_1",
            "input:endpoint",
            &format!("\"{INPUT_CANARY}\""),
        )
        .await;
        let deployment = record(vec![
            slot_ref("env:API_URL", &url),
            slot_ref("input:endpoint", &endpoint),
        ]);
        let held = held_record(&store, &deployment).await;
        let config = ManagerConfig::default();
        let stack = deployment.supplied_stacks.as_ref().unwrap().current.clone();
        let step = HeldValues::of_step(Some(&store), &config, &deployment, &held, stack.as_ref())
            .await
            .unwrap();

        // The values change on the manager after the step loaded them.
        put(&store, "dep_1", "env:API_URL", "replacement").await;
        store
            .delete(
                &ValueScope::deployment("dep_1").unwrap(),
                &"input:endpoint".parse().unwrap(),
            )
            .await
            .unwrap();

        let mut state = state_running_with(CANARY, INPUT_CANARY);
        step.redact(Some(&mut state)).unwrap();
        let saved = saved_json(&state);
        assert!(!saved.contains(CANARY), "{saved}");
        assert!(!saved.contains(INPUT_CANARY), "{saved}");

        // A report this manager did not watch finds the changed variable by
        // the digest it was planned with.
        let mut reported = state_running_with(CANARY, INPUT_CANARY);
        HeldValues::current(
            Some(&store),
            &config,
            &NoReleases,
            &deployment,
            Some(&reported),
        )
        .await
        .unwrap()
        .redact(Some(&mut reported))
        .unwrap();
        let saved = saved_json(&reported);
        assert!(!saved.contains(CANARY), "{saved}");
    }

    #[tokio::test]
    async fn another_deployments_values_are_not_redacted() {
        let (_dir, store) = store().await;
        put(&store, "dep_2", "env:API_URL", CANARY).await;
        let deployment = record(Vec::new());
        let mut state = state_running_with(CANARY, INPUT_CANARY);

        HeldValues::current(
            Some(&store),
            &ManagerConfig::default(),
            &NoReleases,
            &deployment,
            Some(&state),
        )
        .await
        .unwrap()
        .redact(Some(&mut state))
        .unwrap();

        assert!(saved_json(&state).contains(CANARY));
    }

    #[tokio::test]
    async fn without_a_store_state_is_left_alone() {
        let deployment = record(Vec::new());
        let mut state = state_running_with(CANARY, INPUT_CANARY);
        HeldValues::current(
            None,
            &ManagerConfig::default(),
            &NoReleases,
            &deployment,
            Some(&state),
        )
        .await
        .unwrap()
        .redact(Some(&mut state))
        .unwrap();
        assert!(saved_json(&state).contains(CANARY));
    }

    #[tokio::test]
    async fn a_variable_another_source_also_gives_is_still_put_back() {
        let (_dir, store) = store().await;
        // The stack input's default maps to ENDPOINT too, with the same value
        // the held variable has.
        let url = put(&store, "dep_1", "env:ENDPOINT", "same").await;
        let mut deployment = record(vec![slot_ref("env:ENDPOINT", &url)]);
        for stack in deployment
            .supplied_stacks
            .iter_mut()
            .flat_map(|stacks| [&mut stacks.current, &mut stacks.desired])
            .flatten()
        {
            stack.inputs[0].default = Some(
                serde_json::from_value(serde_json::json!({"type": "string", "value": "same"}))
                    .unwrap(),
            );
        }
        let held = held_record(&store, &deployment).await;
        let config = ManagerConfig::default();
        let stack = deployment.supplied_stacks.as_ref().unwrap().current.clone();
        let step = HeldValues::of_step(Some(&store), &config, &deployment, &held, stack.as_ref())
            .await
            .unwrap();
        let mut state = state_running_with(CANARY, "same");
        let original = serde_json::to_value(&state).unwrap();

        step.redact(Some(&mut state)).unwrap();
        assert!(
            !saved_json(&state).contains("\"same\""),
            "{}",
            saved_json(&state)
        );
        step.restore(Some(&mut state)).unwrap();

        assert_eq!(serde_json::to_value(&state).unwrap(), original);
    }

    #[tokio::test]
    async fn a_report_without_state_or_with_a_gone_release_is_still_accepted() {
        let (_dir, store) = store().await;
        put(&store, "dep_1", "env:API_URL", CANARY).await;
        put(
            &store,
            "dep_1",
            "input:endpoint",
            &format!("\"{INPUT_CANARY}\""),
        )
        .await;
        let mut deployment = record(Vec::new());
        deployment.supplied_stacks = None;
        deployment.current_release_id = Some("rel_gone".to_string());
        let config = ManagerConfig::default();

        // No state to redact: nothing to look up.
        HeldValues::current(Some(&store), &config, &NoReleases, &deployment, None)
            .await
            .expect("no state, no lookup");

        // The release is gone: held variables are still redacted.
        let mut state = state_running_with(CANARY, INPUT_CANARY);
        HeldValues::current(
            Some(&store),
            &config,
            &NoReleases,
            &deployment,
            Some(&state),
        )
        .await
        .expect("a gone release does not refuse the report")
        .redact(Some(&mut state))
        .unwrap();
        assert!(
            !saved_json(&state).contains(CANARY),
            "{}",
            saved_json(&state)
        );
        assert!(
            !saved_json(&state).contains(INPUT_CANARY),
            "a held input is redacted by its content: {}",
            saved_json(&state)
        );
    }

    #[tokio::test]
    async fn a_served_input_value_is_still_redacted_after_the_input_is_changed_and_deleted() {
        let (_dir, store) = store().await;
        let url = put(&store, "dep_1", "env:API_URL", CANARY).await;
        let endpoint = put(
            &store,
            "dep_1",
            "input:endpoint",
            &format!("\"{INPUT_CANARY}\""),
        )
        .await;
        let deployment = record(vec![
            slot_ref("env:API_URL", &url),
            slot_ref("input:endpoint", &endpoint),
        ]);
        let held = held_record(&store, &deployment).await;
        let stack = deployment.supplied_stacks.as_ref().unwrap().current.clone();
        HeldValues::of_step(
            Some(&store),
            &ManagerConfig::default(),
            &deployment,
            &held,
            stack.as_ref(),
        )
        .await
        .unwrap();

        let scope = ValueScope::deployment("dep_1").unwrap();
        put(&store, "dep_1", "env:API_URL", "another-url").await;
        put(&store, "dep_1", "input:endpoint", "\"another-endpoint\"").await;
        store
            .delete(&scope, &"env:API_URL".parse().unwrap())
            .await
            .unwrap();
        store
            .delete(&scope, &"input:endpoint".parse().unwrap())
            .await
            .unwrap();
        let mut deleted = record(Vec::new());
        deleted.supplied_stacks = None;
        let mut state = state_running_with(CANARY, INPUT_CANARY);

        HeldValues::current(
            Some(&store),
            &ManagerConfig::default(),
            &NoReleases,
            &deleted,
            Some(&state),
        )
        .await
        .unwrap()
        .redact(Some(&mut state))
        .unwrap();

        assert!(
            !saved_json(&state).contains(CANARY),
            "{}",
            saved_json(&state)
        );
        assert!(
            !saved_json(&state).contains(INPUT_CANARY),
            "{}",
            saved_json(&state)
        );
    }

    #[tokio::test]
    async fn the_history_of_served_values_holds_digests_only_and_is_not_listed() {
        let (_dir, store) = store().await;
        let url = put(&store, "dep_1", "env:API_URL", CANARY).await;
        let deployment = record(vec![slot_ref("env:API_URL", &url)]);
        let held = held_record(&store, &deployment).await;
        HeldValues::of_step(
            Some(&store),
            &ManagerConfig::default(),
            &deployment,
            &held,
            None,
        )
        .await
        .unwrap();
        let scope = ValueScope::deployment("dep_1").unwrap();

        let served = store.served(&scope).await.unwrap();
        assert_eq!(served, vec![("API_URL".to_string(), url)]);
        let listed = store.list(&scope).await.unwrap();
        assert_eq!(listed.len(), 1, "only the value itself is listed");
        assert_eq!(listed[0].slot.as_str(), "env:API_URL");
        assert!(store
            .list_prefix(&scope, "served:")
            .await
            .unwrap()
            .is_empty());
        let raw = format!("{served:?}");
        assert!(!raw.contains(CANARY));
    }
}
