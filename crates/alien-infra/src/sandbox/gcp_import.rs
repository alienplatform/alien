//! Importers for the GCP Agent Platform sandbox and its reasoning engine.

use alien_core::{
    import::{
        data::{GcpAgentPlatformEngineImportData, GcpSandboxImportData},
        ImportContext,
    },
    ErrorData as CoreErrorData, ResourceStatus, Result, Sandbox, SandboxEgress, StackResourceState,
};
use alien_error::AlienError;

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
    /// and the preview signing identity. The template, the egress signing key's public half and
    /// the private endpoint are the controller's, so a re-import of the same sandbox keeps its
    /// state and takes only those two facts. Replacing it would send a serving sandbox back to its
    /// create entry, where an `internet` sandbox finds its signing key already written and stops.
    ///
    /// The fresh import still wins in three cases. A torn-down entry, or one in another region,
    /// holds nothing to keep. An `internet` sandbox with no gateway and no key yet, one that served
    /// before its gateway existed, gets the gateway only from the create entry; the template it
    /// builds there replaces the old one, which the reap after it removes.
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
        let imported_controller = read_controller(imported_state, ctx)?;
        let mut merged = read_controller(existing_state, ctx)?;

        let torn_down = matches!(
            existing.status,
            ResourceStatus::Deleted | ResourceStatus::Deleting
        );
        let needs_gateway = ctx
            .resource
            .config
            .downcast_ref::<Sandbox>()
            .is_some_and(|sandbox| sandbox.egress == SandboxEgress::Internet)
            && !merged.egress_ready
            && merged.egress_public_key.is_none();
        if torn_down || needs_gateway || merged.region != imported_controller.region {
            return Ok(imported);
        }
        merged.preview_service_account = imported_controller.preview_service_account.clone();

        // A retry of a failed sandbox resumes from the state saved at the failure, so that state
        // takes the new signing identity too.
        let last_failed_state = match existing.last_failed_state.clone() {
            Some(state) => {
                let mut failed = read_controller(state, ctx)?;
                failed.preview_service_account =
                    imported_controller.preview_service_account.clone();
                Some(write_controller(&failed, ctx)?)
            }
            None => None,
        };

        let remote_binding_params = if ctx.resource.publishes_binding_params() {
            merged.get_binding_params().map_err(|error| {
                AlienError::new(CoreErrorData::GenericError {
                    message: format!(
                        "binding params extraction failed for resource '{}': {error}",
                        ctx.resource_id
                    ),
                })
            })?
        } else {
            None
        };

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
) -> Result<GcpAgentPlatformTemplateController> {
    serde_json::from_value(state).map_err(|error| {
        AlienError::new(CoreErrorData::GenericError {
            message: format!(
                "sandbox '{}' has unreadable controller state: {error}",
                ctx.resource_id
            ),
        })
    })
}

fn write_controller(
    controller: &GcpAgentPlatformTemplateController,
    ctx: &ImportContext<'_>,
) -> Result<serde_json::Value> {
    serialize_controller(controller).map_err(|error| {
        AlienError::new(CoreErrorData::JsonSerializationFailed {
            reason: format!(
                "controller serialization failed for resource '{}': {error}",
                ctx.resource_id
            ),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
        edit: impl FnOnce(&mut GcpAgentPlatformTemplateController),
    ) -> StackResourceState {
        let mut controller = controller_of(state.internal_state.take().unwrap());
        edit(&mut controller);
        state.internal_state = Some(serialize_controller(&controller).unwrap());
        state
    }

    /// The state of an `internet` sandbox that has served: its template, its gateway ready, and
    /// the public half of the egress signing key it wrote.
    fn serving(state: StackResourceState) -> StackResourceState {
        let mut state = with_controller(state, |controller| {
            controller.state = GcpAgentPlatformTemplateState::Ready;
            controller.template_id = Some("1234567890".to_string());
            controller.egress_ready = true;
            controller.egress_public_key = Some(crate::sandbox::egress::GatewayPublicKey {
                kid: "kid-1".to_string(),
                public_key: "public-1".to_string(),
            });
        });
        state.status = ResourceStatus::Running;
        state
    }

    /// A setup rerun keeps a serving sandbox serving: without its key's public half an
    /// `internet` sandbox cannot start again, since the key is already written.
    #[test]
    fn a_setup_rerun_keeps_the_template_and_signing_key_of_a_serving_sandbox() {
        let settings = StackSettings::default();
        let sandbox = entry(internet_sandbox_config(), ResourceLifecycle::Frozen);
        let ctx = import_context(&settings, &sandbox, "agents");
        let existing = serving(import(&ctx, "old-preview@proj.iam.gserviceaccount.com"));

        let merged = GcpSandboxImporter
            .merge_reimport(
                existing,
                import(&ctx, "new-preview@proj.iam.gserviceaccount.com"),
                &ctx,
            )
            .expect("a re-import merges");

        assert_eq!(merged.status, ResourceStatus::Running);
        let merged = controller(&merged);
        assert!(matches!(merged.state, GcpAgentPlatformTemplateState::Ready));
        assert_eq!(merged.template_id.as_deref(), Some("1234567890"));
        assert!(merged.egress_ready);
        assert_eq!(
            merged.egress_public_key.map(|key| key.kid),
            Some("kid-1".to_string())
        );
        // What setup owns comes from the new import.
        assert_eq!(
            merged.preview_service_account.as_deref(),
            Some("new-preview@proj.iam.gserviceaccount.com")
        );
    }

    /// An `internet` sandbox that served before its gateway existed has no key yet, and only the
    /// create entry gives it one, so its re-import starts it again.
    #[test]
    fn a_setup_rerun_gives_an_internet_sandbox_without_a_gateway_its_gateway() {
        let settings = StackSettings::default();
        let sandbox = entry(internet_sandbox_config(), ResourceLifecycle::Frozen);
        let ctx = import_context(&settings, &sandbox, "agents");
        let existing = with_controller(
            serving(import(&ctx, "preview@proj.iam.gserviceaccount.com")),
            |controller| {
                controller.egress_ready = false;
                controller.egress_public_key = None;
            },
        );

        let merged = GcpSandboxImporter
            .merge_reimport(
                existing,
                import(&ctx, "preview@proj.iam.gserviceaccount.com"),
                &ctx,
            )
            .expect("a re-import merges");

        assert_eq!(merged.status, ResourceStatus::Provisioning);
        assert!(matches!(
            controller(&merged).state,
            GcpAgentPlatformTemplateState::CreateStart
        ));
    }

    /// A retry of a failed sandbox resumes from the state saved at the failure, which must carry
    /// the signing identity setup now holds, not the one it replaced.
    #[test]
    fn a_setup_rerun_gives_a_failed_sandbox_the_new_signing_identity_for_its_retry() {
        let settings = StackSettings::default();
        let sandbox = entry(internet_sandbox_config(), ResourceLifecycle::Frozen);
        let ctx = import_context(&settings, &sandbox, "agents");
        let mut existing = serving(import(&ctx, "old-preview@proj.iam.gserviceaccount.com"));
        existing.last_failed_state = existing.internal_state.clone();
        existing.status = ResourceStatus::UpdateFailed;

        let merged = GcpSandboxImporter
            .merge_reimport(
                existing,
                import(&ctx, "new-preview@proj.iam.gserviceaccount.com"),
                &ctx,
            )
            .expect("a re-import merges");

        assert_eq!(merged.status, ResourceStatus::UpdateFailed);
        let failed = controller_of(merged.last_failed_state.expect("the failed state is kept"));
        assert_eq!(failed.template_id.as_deref(), Some("1234567890"));
        assert_eq!(
            failed.preview_service_account.as_deref(),
            Some("new-preview@proj.iam.gserviceaccount.com")
        );
    }

    /// A deleted sandbox holds nothing to keep, so its re-import starts it again.
    #[test]
    fn a_setup_rerun_over_a_deleted_sandbox_starts_it_again() {
        let settings = StackSettings::default();
        let sandbox = entry(internet_sandbox_config(), ResourceLifecycle::Frozen);
        let ctx = import_context(&settings, &sandbox, "agents");
        let mut existing = serving(import(&ctx, "preview@proj.iam.gserviceaccount.com"));
        existing.status = ResourceStatus::Deleted;

        let merged = GcpSandboxImporter
            .merge_reimport(
                existing,
                import(&ctx, "preview@proj.iam.gserviceaccount.com"),
                &ctx,
            )
            .expect("a re-import merges");

        assert_eq!(merged.status, ResourceStatus::Provisioning);
        assert!(matches!(
            controller(&merged).state,
            GcpAgentPlatformTemplateState::CreateStart
        ));
        assert_eq!(controller(&merged).template_id, None);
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
