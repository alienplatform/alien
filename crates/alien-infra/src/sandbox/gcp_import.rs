//! Importers for the GCP Agent Platform sandbox and its reasoning engine.

use alien_core::{
    import::{
        data::{GcpAgentPlatformEngineImportData, GcpSandboxImportData},
        ImportContext,
    },
    ErrorData as CoreErrorData, ResourceStatus, Result, StackResourceState,
};
use alien_error::{AlienError, Context, IntoAlienError};

use crate::core::{serialize_controller, ResourceController};
use crate::import::ResourceImporter;
use crate::import_helpers::{make_imported_state, make_imported_state_with_status};
use crate::sandbox::{
    GcpAgentPlatformEngineController, GcpAgentPlatformEngineState,
    GcpAgentPlatformTemplateController, GcpAgentPlatformTemplateState,
};

/// Last path segment of a resource name — the bare id the client interpolates back into its paths.
///
/// Terraform reports the engine as `projects/…/reasoningEngines/{id}`, and the client builds that
/// path itself, so a whole name stored here would be interpolated into a doubled path.
fn last_segment(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// Reasoning-engine importer.
///
/// Registered only for a Frozen engine, which the setup stack created and owns. It imports Ready:
/// there is no runtime-owned step left, and the template controller reads the id from here.
#[derive(Debug, Default)]
pub struct GcpAgentPlatformEngineImporter;

impl ResourceImporter for GcpAgentPlatformEngineImporter {
    type ImportData = GcpAgentPlatformEngineImportData;

    fn import(
        &self,
        data: GcpAgentPlatformEngineImportData,
        ctx: &ImportContext<'_>,
    ) -> Result<StackResourceState> {
        let controller = GcpAgentPlatformEngineController {
            state: GcpAgentPlatformEngineState::Ready,
            engine_id: Some(last_segment(&data.engine_id).to_string()),
            pending_operation: None,
            created_here: false,
            _internal_stay_count: None,
        };
        make_imported_state(controller, ctx)
    }
}

/// Sandbox importer.
///
/// The sandbox is the environment template, which a release owns under either lifecycle: setup
/// never creates one, so this imports at the create entry state and the deployment loop builds the
/// first template from the engine it depends on.
#[derive(Debug, Default)]
pub struct GcpSandboxImporter;

impl ResourceImporter for GcpSandboxImporter {
    type ImportData = GcpSandboxImportData;

    fn import(
        &self,
        data: GcpSandboxImportData,
        ctx: &ImportContext<'_>,
    ) -> Result<StackResourceState> {
        let controller = GcpAgentPlatformTemplateController {
            state: GcpAgentPlatformTemplateState::CreateStart,
            region: Some(data.region),
            preview_service_account: data.preview_service_account,
            ..Default::default()
        };
        make_imported_state_with_status(controller, ctx, ResourceStatus::Provisioning)
    }

    /// A setup rerun re-imports the sandbox, and the import knows only what setup owns: the region
    /// and the preview signing identity. A serving sandbox in the same region keeps its state and
    /// takes only the new signing identity: replacing it would send it back to its create entry
    /// for nothing.
    ///
    /// Every other sandbox takes the fresh import, so its create starts again from the entry
    /// with the config this release declares. A failed step retried would give the same answer,
    /// and a changed config there would wait for setup again. The fresh state keeps the egress
    /// signing key's public half and what the controller wrote with it, so the create reuses the
    /// key it finds in the vault instead of stopping on it.
    fn merge_reimport(
        &self,
        existing: StackResourceState,
        imported: StackResourceState,
        ctx: &ImportContext<'_>,
    ) -> Result<StackResourceState> {
        let (Some(existing_state), Some(imported_state)) = (
            existing.internal_state.clone(),
            imported.internal_state.clone(),
        ) else {
            return Ok(imported);
        };
        let imported_controller = read_controller(imported_state, ctx, "imported")?;
        let mut merged = read_controller(existing_state, ctx, "saved")?;

        let serving = matches!(
            existing.status,
            ResourceStatus::Running | ResourceStatus::RefreshFailed
        );
        if !serving || merged.region != imported_controller.region {
            let mut fresh = imported_controller;
            fresh.egress_public_key = merged.egress_public_key;
            fresh.egress_config_digest = merged.egress_config_digest;
            fresh.egress_replica_secret_ready = merged.egress_replica_secret_ready;
            return Ok(StackResourceState {
                internal_state: Some(write_controller(&fresh, ctx)?),
                ..imported
            });
        }
        merged.preview_service_account = imported_controller.preview_service_account.clone();

        // A retry of a failed sandbox resumes from the state saved at the failure, so that state
        // takes the new signing identity too.
        let last_failed_state = match existing.last_failed_state.clone() {
            Some(state) => {
                let mut failed = read_controller(state, ctx, "saved")?;
                failed.preview_service_account =
                    imported_controller.preview_service_account.clone();
                Some(write_controller(&failed, ctx)?)
            }
            None => None,
        };

        let remote_binding_params = if ctx.resource.publishes_binding_params() {
            merged
                .get_binding_params()
                .context(CoreErrorData::GenericError {
                    message: format!(
                        "binding params extraction failed for resource '{}'",
                        ctx.resource_id
                    ),
                })?
        } else {
            None
        };

        // The recorded config stays the installed one, so a release that changed the sandbox still
        // reaches the update flow, which replaces the template.
        Ok(StackResourceState {
            internal_state: Some(write_controller(&merged, ctx)?),
            outputs: merged.get_outputs(),
            remote_binding_params,
            last_failed_state,
            lifecycle: Some(ctx.resource.lifecycle),
            ..existing
        })
    }
}

fn read_controller(
    state: serde_json::Value,
    ctx: &ImportContext<'_>,
    which: &str,
) -> Result<GcpAgentPlatformTemplateController> {
    serde_json::from_value(state).map_err(|error| {
        AlienError::new(CoreErrorData::JsonDeserializationFailed {
            reason: format!(
                "{which} controller state of sandbox '{}': {error}",
                ctx.resource_id
            ),
        })
    })
}

fn write_controller(
    controller: &GcpAgentPlatformTemplateController,
    ctx: &ImportContext<'_>,
) -> Result<serde_json::Value> {
    serialize_controller(controller).into_alien_error().context(
        CoreErrorData::JsonSerializationFailed {
            reason: format!("controller state of sandbox '{}'", ctx.resource_id),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::StackResourceStateExt;
    use crate::import::ImporterRegistry;
    use alien_core::{
        GcpAgentPlatformEngine, Platform, Resource, ResourceEntry, ResourceLifecycle, Sandbox,
        SandboxCode, SandboxEgress, SandboxLifecyclePolicy, StackSettings,
    };

    fn import_context<'a>(
        settings: &'a StackSettings,
        entry: &'a ResourceEntry,
        resource_id: &'a str,
    ) -> ImportContext<'a> {
        ImportContext {
            resource_id,
            platform: Platform::Gcp,
            region: "us-central1",
            stack_settings: settings,
            management_config: None,
            resource: entry,
        }
    }

    fn entry(config: Resource, lifecycle: ResourceLifecycle) -> ResourceEntry {
        ResourceEntry {
            config,
            lifecycle,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        }
    }

    fn sandbox_config() -> Resource {
        sandbox_config_with(SandboxEgress::None)
    }

    fn sandbox_config_with(egress: SandboxEgress) -> Resource {
        Resource::new(
            Sandbox::new("agents".to_string())
                .code(SandboxCode::Image {
                    image: "python:3.12".to_string(),
                    bundled_from: None,
                })
                .egress(egress)
                .lifecycle(SandboxLifecyclePolicy {
                    max_lifetime_seconds: None,
                    idle_pause_seconds: None,
                    ..Default::default()
                })
                .build(),
        )
    }

    /// The imported id is the one the setup stack registered, reduced to the bare segment the
    /// client interpolates. A fabricated id, or a whole resource name left unreduced, builds a
    /// path that no engine answers — and the first session, not the install, is where that shows.
    #[test]
    fn the_engine_importer_seeds_ready_with_the_id_from_the_ref() {
        let settings = StackSettings::default();
        let engine = entry(
            Resource::new(GcpAgentPlatformEngine::new("agents-engine".to_string()).build()),
            ResourceLifecycle::Frozen,
        );
        let ctx = import_context(&settings, &engine, "agents-engine");

        let state = GcpAgentPlatformEngineImporter
            .import(
                GcpAgentPlatformEngineImportData {
                    engine_id: "projects/p/locations/us-central1/reasoningEngines/7788990011"
                        .to_string(),
                },
                &ctx,
            )
            .expect("a frozen engine imports");

        assert_eq!(state.status, ResourceStatus::Running);
        let controller: GcpAgentPlatformEngineController = serde_json::from_value(
            state
                .internal_state
                .expect("the importer records controller state"),
        )
        .expect("the engine controller state parses");
        assert_eq!(controller.engine_id.as_deref(), Some("7788990011"));
        assert!(matches!(
            controller.state,
            GcpAgentPlatformEngineState::Ready
        ));
    }

    /// The environment template is release-owned whoever owns the engine, so the sandbox imports at
    /// the create entry rather than Ready: importing Ready would publish a binding to a template
    /// nothing has built.
    #[test]
    fn the_sandbox_importer_seeds_the_template_at_its_create_entry() {
        let settings = StackSettings::default();
        let sandbox = entry(sandbox_config(), ResourceLifecycle::Frozen);
        let ctx = import_context(&settings, &sandbox, "agents");

        let state = GcpSandboxImporter
            .import(
                GcpSandboxImportData {
                    region: "us-central1".to_string(),
                    preview_service_account: Some(
                        "agents-preview@proj.iam.gserviceaccount.com".to_string(),
                    ),
                },
                &ctx,
            )
            .expect("a sandbox imports");

        assert_eq!(state.status, ResourceStatus::Provisioning);
        let controller: GcpAgentPlatformTemplateController = serde_json::from_value(
            state
                .internal_state
                .expect("the importer records controller state"),
        )
        .expect("the template controller state parses");
        assert!(matches!(
            controller.state,
            GcpAgentPlatformTemplateState::CreateStart
        ));
        assert_eq!(controller.template_id, None);
        // The signing identity setup created rides into the controller that builds the binding.
        assert_eq!(
            controller.preview_service_account.as_deref(),
            Some("agents-preview@proj.iam.gserviceaccount.com")
        );
    }

    fn internet_sandbox_config() -> Resource {
        sandbox_config_with(SandboxEgress::Internet)
    }

    /// A sandbox whose binding reaches workloads, the way a sandbox a worker uses is declared.
    fn published(config: Resource) -> ResourceEntry {
        let mut entry = entry(config, ResourceLifecycle::Frozen);
        entry.remote_access = true;
        entry
    }

    fn import(ctx: &ImportContext<'_>, preview_service_account: &str) -> StackResourceState {
        GcpSandboxImporter
            .import(
                GcpSandboxImportData {
                    region: "us-central1".to_string(),
                    preview_service_account: Some(preview_service_account.to_string()),
                },
                ctx,
            )
            .expect("a sandbox imports")
    }

    fn controller_of(state: serde_json::Value) -> GcpAgentPlatformTemplateController {
        serde_json::from_value(state).unwrap()
    }

    fn controller(state: &StackResourceState) -> GcpAgentPlatformTemplateController {
        controller_of(state.internal_state.clone().unwrap())
    }

    fn with_controller(
        mut state: StackResourceState,
        status: ResourceStatus,
        edit: impl FnOnce(&mut GcpAgentPlatformTemplateController),
    ) -> StackResourceState {
        let mut controller = controller_of(state.internal_state.take().unwrap());
        edit(&mut controller);
        state.internal_state = Some(serialize_controller(&controller).unwrap());
        state.status = status;
        state
    }

    /// The state of a sandbox that has served: its engine and template, and for an `internet`
    /// sandbox its gateway ready and the public half of the egress signing key it wrote.
    fn serving(state: StackResourceState, internet: bool) -> StackResourceState {
        with_controller(state, ResourceStatus::Running, |controller| {
            controller.state = GcpAgentPlatformTemplateState::Ready;
            controller.engine = Some("7788990011".to_string());
            controller.project_id = Some("proj".to_string());
            controller.template_id = Some("1234567890".to_string());
            if internet {
                controller.egress_ready = true;
                controller.egress_public_key = Some(crate::sandbox::egress::GatewayPublicKey {
                    kid: "kid-1".to_string(),
                    public_key: "public-1".to_string(),
                });
            }
        })
    }

    fn merge(
        ctx: &ImportContext<'_>,
        existing: StackResourceState,
        preview_service_account: &str,
    ) -> StackResourceState {
        GcpSandboxImporter
            .merge_reimport(existing, import(ctx, preview_service_account), ctx)
            .expect("a re-import merges")
    }

    fn published_preview_account(state: &StackResourceState) -> Option<String> {
        state.remote_binding_params.as_ref()?["previewServiceAccount"]
            .as_str()
            .map(str::to_string)
    }

    /// A setup rerun keeps a serving sandbox serving: without its key's public half an
    /// `internet` sandbox cannot start again, since the key is already written. Its binding
    /// carries the signing identity setup now holds.
    #[test]
    fn a_setup_rerun_keeps_the_template_and_signing_key_of_a_serving_sandbox() {
        let settings = StackSettings::default();
        let sandbox = published(internet_sandbox_config());
        let ctx = import_context(&settings, &sandbox, "agents");
        let existing = serving(import(&ctx, "old@proj.iam.gserviceaccount.com"), true);

        let merged = merge(&ctx, existing, "new@proj.iam.gserviceaccount.com");

        assert_eq!(merged.status, ResourceStatus::Running);
        assert_eq!(
            published_preview_account(&merged).as_deref(),
            Some("new@proj.iam.gserviceaccount.com")
        );
        let merged = controller(&merged);
        assert!(matches!(merged.state, GcpAgentPlatformTemplateState::Ready));
        assert_eq!(merged.template_id.as_deref(), Some("1234567890"));
        assert!(merged.egress_ready);
        assert_eq!(
            merged.egress_public_key.map(|key| key.kid),
            Some("kid-1".to_string())
        );
    }

    /// A serving sandbox without `internet` egress has no gateway to set up and stays as it is.
    #[test]
    fn a_setup_rerun_keeps_a_serving_sandbox_without_internet_egress_serving() {
        let settings = StackSettings::default();
        let sandbox = published(sandbox_config());
        let ctx = import_context(&settings, &sandbox, "agents");
        let existing = serving(import(&ctx, "preview@proj.iam.gserviceaccount.com"), false);

        let merged = merge(&ctx, existing, "preview@proj.iam.gserviceaccount.com");

        assert_eq!(merged.status, ResourceStatus::Running);
        assert!(matches!(
            controller(&merged).state,
            GcpAgentPlatformTemplateState::Ready
        ));
        assert_eq!(
            controller(&merged).template_id.as_deref(),
            Some("1234567890")
        );
    }

    /// An `internet` sandbox that served before its gateway existed has no key. A re-import leaves
    /// it as it was; only its create writes a key.
    #[test]
    fn a_setup_rerun_keeps_an_internet_sandbox_without_a_gateway_as_it_was() {
        let settings = StackSettings::default();
        let sandbox = published(internet_sandbox_config());
        let ctx = import_context(&settings, &sandbox, "agents");
        let existing = with_controller(
            serving(import(&ctx, "preview@proj.iam.gserviceaccount.com"), true),
            ResourceStatus::Running,
            |controller| {
                controller.egress_ready = false;
                controller.egress_public_key = None;
            },
        );

        let merged = merge(&ctx, existing, "preview@proj.iam.gserviceaccount.com");

        assert_eq!(merged.status, ResourceStatus::Running);
        let merged = controller(&merged);
        assert!(matches!(merged.state, GcpAgentPlatformTemplateState::Ready));
        assert_eq!(merged.template_id.as_deref(), Some("1234567890"));
        assert!(merged.egress_public_key.is_none());
    }

    /// Every sandbox that is not serving: mid-create between its key and its gateway, a create
    /// that failed before or after its template, a failed update, and one being deleted.
    fn not_serving(ctx: &ImportContext<'_>) -> Vec<(&'static str, StackResourceState)> {
        let installed = sandbox_config_with(SandboxEgress::None);
        let base = serving(import(ctx, "old@proj.iam.gserviceaccount.com"), true);
        let with_gateway = |controller: &mut GcpAgentPlatformTemplateController| {
            controller.egress_gateway = Some(alien_core::bindings::SandboxEgressBinding::Policy(
                SandboxEgress::Internet,
            ));
            controller.egress_config_digest = Some("digest-1".to_string());
            controller.egress_replica_secret_ready = true;
            controller.private_endpoint = Some("10.44.0.5".to_string());
        };
        let failed = |status, edit: &dyn Fn(&mut GcpAgentPlatformTemplateController)| {
            let mut state = with_controller(base.clone(), status, |controller| {
                with_gateway(controller);
                edit(controller);
            });
            state.last_failed_state = state.internal_state.clone();
            state.config = installed.clone();
            state
        };
        vec![
            (
                "between key and gateway",
                failed(ResourceStatus::Provisioning, &|controller| {
                    controller.state = GcpAgentPlatformTemplateState::PublishingEgressConfig;
                    controller.template_id = None;
                    controller.egress_ready = false;
                }),
            ),
            (
                "create failed before its template",
                failed(ResourceStatus::ProvisionFailed, &|controller| {
                    controller.state = GcpAgentPlatformTemplateState::CreateFailed;
                    controller.template_id = None;
                    controller.private_endpoint = None;
                }),
            ),
            (
                "template replace failed",
                failed(ResourceStatus::ProvisionFailed, &|controller| {
                    controller.state = GcpAgentPlatformTemplateState::CreateFailed;
                    controller.pending_template_id = Some("2233445566".to_string());
                }),
            ),
            (
                "update failed",
                failed(ResourceStatus::UpdateFailed, &|controller| {
                    controller.state = GcpAgentPlatformTemplateState::UpdateFailed;
                }),
            ),
            (
                "deleting",
                failed(ResourceStatus::Deleting, &|controller| {
                    controller.state = GcpAgentPlatformTemplateState::DeleteStart;
                }),
            ),
        ]
    }

    /// A sandbox that is not serving starts its create again with this release's config. It
    /// keeps the signing key and what the controller wrote with it, so the create reuses the key
    /// in the vault, and it rebuilds the gateway binding from the network setup now describes.
    #[test]
    fn a_setup_rerun_restarts_a_sandbox_that_is_not_serving_with_the_key_it_wrote() {
        let settings = StackSettings::default();
        let sandbox = published(internet_sandbox_config());
        let ctx = import_context(&settings, &sandbox, "agents");
        for (case, existing) in not_serving(&ctx) {
            let merged = merge(&ctx, existing, "new@proj.iam.gserviceaccount.com");

            assert_eq!(merged.status, ResourceStatus::Provisioning, "{case}");
            assert!(merged.last_failed_state.is_none(), "{case}");
            assert_eq!(merged.config, internet_sandbox_config(), "{case}");
            let merged = controller(&merged);
            assert!(
                matches!(merged.state, GcpAgentPlatformTemplateState::CreateStart),
                "{case}"
            );
            assert_eq!(merged.template_id, None, "{case}");
            assert_eq!(
                merged.egress_public_key.map(|key| key.kid),
                Some("kid-1".to_string()),
                "{case}"
            );
            assert_eq!(
                merged.egress_config_digest.as_deref(),
                Some("digest-1"),
                "{case}"
            );
            assert!(merged.egress_replica_secret_ready, "{case}");
            assert!(!merged.egress_ready, "{case}");
            assert!(merged.egress_gateway.is_none(), "{case}");
            assert!(merged.private_endpoint.is_none(), "{case}");
            assert_eq!(
                merged.preview_service_account.as_deref(),
                Some("new@proj.iam.gserviceaccount.com"),
                "{case}"
            );
        }
    }

    /// After a re-import, the plan for a release that changed the sandbox never asks for setup
    /// again: a serving sandbox is updated and any other is created from its entry.
    #[test]
    fn after_a_setup_rerun_a_changed_sandbox_never_waits_for_setup_again() {
        use crate::core::StackExecutor;
        use alien_core::{ClientConfig, GcpAgentPlatformEngine, InitialSetupAuthority, Stack};
        use alien_gcp_clients::{GcpClientConfig, GcpClientConfigExt};

        let settings = StackSettings::default();
        let sandbox = published(internet_sandbox_config());
        let ctx = import_context(&settings, &sandbox, "agents");
        let engine_config =
            Resource::new(GcpAgentPlatformEngine::new("agents-engine".to_string()).build());
        let engine_entry = entry(engine_config, ResourceLifecycle::Frozen);
        let engine = GcpAgentPlatformEngineImporter
            .import(
                GcpAgentPlatformEngineImportData {
                    engine_id: "7788990011".to_string(),
                },
                &import_context(&settings, &engine_entry, "agents-engine"),
            )
            .expect("the engine imports");

        let mut changed = internet_sandbox_config();
        changed
            .downcast_mut::<Sandbox>()
            .expect("a sandbox")
            .lifecycle
            .max_lifetime_seconds = Some(600);
        let mut sandbox_entry = published(changed);
        sandbox_entry.dependencies = vec![alien_core::ResourceRef::new(
            GcpAgentPlatformEngine::RESOURCE_TYPE,
            "agents-engine".to_string(),
        )];
        let stack = Stack::new("rerun".to_string())
            .add_entry(engine_entry)
            .add_entry(sandbox_entry)
            .build();
        let deployment_config = alien_core::DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(alien_core::ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();
        let executor =
            StackExecutor::builder(&stack, ClientConfig::Gcp(Box::new(GcpClientConfig::mock())))
                .deployment_config(&deployment_config)
                .initial_setup_authority(InitialSetupAuthority::ImportedHandoff)
                .build()
                .expect("an executor");

        let mut cases = not_serving(&ctx);
        cases.push((
            "serving",
            serving(import(&ctx, "old@proj.iam.gserviceaccount.com"), true),
        ));
        for (case, existing) in cases {
            let merged = merge(&ctx, existing, "new@proj.iam.gserviceaccount.com");
            let mut state = alien_core::StackState::new(Platform::Gcp);
            state
                .resources
                .insert("agents-engine".to_string(), engine.clone());
            state.resources.insert("agents".to_string(), merged);

            let plan = executor.plan(&state).expect("a plan");
            assert!(plan.setup_required.is_empty(), "{case}: {plan:?}");
        }
    }

    /// A kept sandbox keeps the config it was installed with, so a release that changed it still
    /// reaches the update flow, which replaces the template.
    #[test]
    fn a_setup_rerun_keeps_the_installed_config_of_a_serving_sandbox() {
        let settings = StackSettings::default();
        let sandbox = published(internet_sandbox_config());
        let ctx = import_context(&settings, &sandbox, "agents");
        let mut existing = serving(import(&ctx, "preview@proj.iam.gserviceaccount.com"), true);
        let installed = sandbox_config_with(SandboxEgress::None);
        existing.config = installed.clone();

        let merged = merge(&ctx, existing, "preview@proj.iam.gserviceaccount.com");

        assert_eq!(merged.config, installed);
    }

    /// A retry of a sandbox whose refresh failed resumes from the state saved at the failure,
    /// which must carry the signing identity setup now holds, not the one it replaced.
    #[test]
    fn a_setup_rerun_gives_a_failed_refresh_the_new_signing_identity_for_its_retry() {
        let settings = StackSettings::default();
        let sandbox = published(internet_sandbox_config());
        let ctx = import_context(&settings, &sandbox, "agents");
        let serving = serving(import(&ctx, "old@proj.iam.gserviceaccount.com"), true);
        let mut existing = with_controller(
            serving.clone(),
            ResourceStatus::RefreshFailed,
            |controller| {
                controller.state = GcpAgentPlatformTemplateState::RefreshFailed;
            },
        );
        existing.last_failed_state = serving.internal_state;

        let mut merged = merge(&ctx, existing, "new@proj.iam.gserviceaccount.com");
        assert_eq!(merged.status, ResourceStatus::RefreshFailed);
        assert!(merged.retry_failed().expect("the retry starts"));

        let resumed = controller(&merged);
        assert!(matches!(
            resumed.state,
            GcpAgentPlatformTemplateState::Ready
        ));
        assert_eq!(
            resumed.preview_service_account.as_deref(),
            Some("new@proj.iam.gserviceaccount.com")
        );
    }

    /// A deleted sandbox holds nothing to keep, so its re-import starts it again.
    #[test]
    fn a_setup_rerun_over_a_deleted_sandbox_starts_it_again() {
        let settings = StackSettings::default();
        let sandbox = published(internet_sandbox_config());
        let ctx = import_context(&settings, &sandbox, "agents");
        let existing = with_controller(
            import(&ctx, "preview@proj.iam.gserviceaccount.com"),
            ResourceStatus::Deleted,
            |controller| controller.state = GcpAgentPlatformTemplateState::Deleted,
        );

        let merged = merge(&ctx, existing, "preview@proj.iam.gserviceaccount.com");

        assert_eq!(merged.status, ResourceStatus::Provisioning);
        assert!(matches!(
            controller(&merged).state,
            GcpAgentPlatformTemplateState::CreateStart
        ));
    }

    /// A sandbox in another region is not the one setup now describes, so its re-import starts
    /// it again.
    #[test]
    fn a_setup_rerun_in_another_region_starts_the_sandbox_again() {
        let settings = StackSettings::default();
        let sandbox = published(internet_sandbox_config());
        let ctx = import_context(&settings, &sandbox, "agents");
        let existing = with_controller(
            serving(import(&ctx, "preview@proj.iam.gserviceaccount.com"), true),
            ResourceStatus::Running,
            |controller| {
                controller.region = Some("europe-west1".to_string());
                controller.private_endpoint = Some("10.44.0.5".to_string());
            },
        );

        let merged = merge(&ctx, existing, "preview@proj.iam.gserviceaccount.com");

        assert_eq!(merged.status, ResourceStatus::Provisioning);
        let merged = controller(&merged);
        assert_eq!(merged.template_id, None);
        // The signing key lives in the deployment's vault, not in a region.
        assert_eq!(
            merged.egress_public_key.map(|key| key.kid),
            Some("kid-1".to_string())
        );
        assert_eq!(merged.private_endpoint, None);
    }

    /// Both halves of a GCP sandbox must be registered, or registration of the generated package
    /// fails with `ImportRegistrationMissing` for whichever one is absent.
    #[test]
    fn both_gcp_sandbox_resources_have_a_registered_importer() {
        let registry = ImporterRegistry::built_in();
        for resource_type in [
            Sandbox::RESOURCE_TYPE,
            GcpAgentPlatformEngine::RESOURCE_TYPE,
        ] {
            assert!(
                registry.importer(&resource_type, Platform::Gcp).is_some(),
                "no importer registered for ({resource_type}, gcp)"
            );
        }
    }
}
