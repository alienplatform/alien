use crate::core::ResourceControllerContext;
use crate::error::{ErrorData, Result};
use alien_azure_clients::models::queue::SbQueue;
use alien_core::{
    AzureServiceBusQueueHeartbeatData, HeartbeatBackend, ObservedHealth, Platform,
    ProviderLifecycleState, Queue, QueueHeartbeatData, QueueHeartbeatStatus, QueueOutputs,
    ResourceHeartbeat, ResourceHeartbeatData, ResourceOutputs, ResourceRef, ResourceStatus,
};
use alien_error::{AlienError, Context, ContextError, IntoAlienError};
use alien_macros::controller;
use chrono::Utc;
use std::time::Duration;
use tracing::info;

fn get_queue_name(prefix: &str, name: &str) -> String {
    format!("{}-{}", prefix, name)
}

/// The service default for `maxDeliveryCount`, which a queue returns to when its dead-letter
/// setting is removed.
const AZURE_DEFAULT_MAX_DELIVERY_COUNT: i32 = 10;

/// The dead-letter target's queue name (same namespace, as forwarding requires) and the
/// delivery count, when the queue has a dead-letter setting.
fn desired_dead_letter(
    ctx: &ResourceControllerContext<'_>,
    queue: &Queue,
) -> Option<(String, u32)> {
    queue.dead_letter.as_ref().map(|dead_letter| {
        (
            get_queue_name(ctx.resource_prefix, &dead_letter.queue.id),
            dead_letter.max_attempts,
        )
    })
}

fn dead_letter_key((target, max_attempts): (String, u32)) -> String {
    format!("{target}:{max_attempts}")
}

#[controller]
pub struct AzureQueueController {
    pub(crate) namespace_name: Option<String>,
    pub(crate) queue_name: Option<String>,
    /// The dead-letter setting last written (`<target queue name>:<max deliveries>`). Absent
    /// while the queue has none, so state of queues without one is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dead_letter: Option<String>,
    /// The intent to write the dead-letter settings, recorded (and saved with the state) in a
    /// step of its own before the write is sent in the next step, and cleared once Service Bus
    /// answered. If the manager stops after the write was sent, this is still set in the saved
    /// state although `dead_letter` was not updated, so the next run writes the settings from
    /// the desired stack again (including clearing them). The queue is created without the
    /// settings: they are only ever sent through this intent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) dead_letter_write_started: bool,
}

#[controller]
impl AzureQueueController {
    #[flow_entry(Create)]
    #[handler(
        state = CreateStart,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn create_start(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        let cfg = ctx.get_azure_config()?;
        let mgmt = ctx
            .service_provider
            .get_azure_service_bus_management_client(cfg)?;
        let q = ctx.desired_resource_config::<Queue>()?;

        // Get the namespace name from the dependent Azure Service Bus Namespace resource
        let namespace_ref = ResourceRef::new(
            alien_core::AzureServiceBusNamespace::RESOURCE_TYPE,
            "default-service-bus-namespace",
        );

        let namespace_controller = ctx.require_dependency::<crate::infra_requirements::azure_service_bus_namespace::AzureServiceBusNamespaceController>(&namespace_ref)?;
        let namespace_name = namespace_controller
            .namespace_name
            .as_ref()
            .ok_or_else(|| {
                AlienError::new(ErrorData::DependencyNotReady {
                    resource_id: q.id.clone(),
                    dependency_id: namespace_ref.id.clone(),
                })
            })?;

        self.namespace_name = Some(namespace_name.clone());
        let queue_name = get_queue_name(ctx.resource_prefix, &q.id);

        // Create the queue in the existing namespace
        let resource_group =
            crate::infra_requirements::azure_utils::get_resource_group_name(&ctx.state)?;
        mgmt.create_or_update_queue(
            resource_group,
            namespace_name.clone(),
            queue_name.clone(),
            alien_azure_clients::models::queue::SbQueueProperties {
                accessed_at: None,
                auto_delete_on_idle: None,
                count_details: None,
                created_at: None,
                dead_lettering_on_message_expiration: None,
                default_message_time_to_live: None,
                duplicate_detection_history_time_window: None,
                enable_batched_operations: None,
                enable_express: None,
                enable_partitioning: None,
                forward_dead_lettered_messages_to: None,
                forward_to: None,
                lock_duration: None,
                max_delivery_count: None,
                max_message_size_in_kilobytes: None,
                max_size_in_megabytes: None,
                message_count: None,
                requires_duplicate_detection: None,
                requires_session: None,
                size_in_bytes: None,
                status: None,
                updated_at: None,
            },
        )
        .await
        .context(ErrorData::CloudPlatformError {
            message: format!("Failed to create Service Bus queue '{}'", queue_name),
            resource_id: Some(q.id.clone()),
        })?;

        self.queue_name = Some(queue_name);
        info!(namespace_name=%namespace_name, queue_name=?self.queue_name, "Azure Service Bus queue created");

        Ok(HandlerAction::Continue {
            state: ConfiguringDeadLetter,
            suggested_delay: None,
        })
    }

    #[handler(state = ConfiguringDeadLetter, on_failure = CreateFailed, status = ResourceStatus::Provisioning)]
    async fn configuring_dead_letter(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        self.prepare_dead_letter(ctx)?;
        Ok(HandlerAction::Continue {
            state: ApplyingDeadLetter,
            suggested_delay: None,
        })
    }

    #[handler(state = ApplyingDeadLetter, on_failure = CreateFailed, status = ResourceStatus::Provisioning)]
    async fn applying_dead_letter(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        self.apply_dead_letter(ctx).await?;
        Ok(HandlerAction::Continue {
            state: ApplyingPermissions,
            suggested_delay: None,
        })
    }

    #[handler(
        state = ApplyingPermissions,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn applying_permissions(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let config = ctx.desired_resource_config::<Queue>()?;

        info!(resource_id = %config.id(), "Applying resource-scoped permissions");

        // Apply resource-scoped permissions from the stack
        if let (Some(namespace_name), Some(queue_name)) = (&self.namespace_name, &self.queue_name) {
            use crate::core::ResourcePermissionsHelper;
            use alien_azure_clients::authorization::Scope;

            // Build Azure resource scope for the Service Bus queue
            let resource_scope = Scope::Resource {
                resource_group_name:
                    crate::infra_requirements::azure_utils::get_resource_group_name(ctx.state)?,
                resource_provider: "Microsoft.ServiceBus".to_string(),
                parent_resource_path: Some(format!("namespaces/{}", namespace_name)),
                resource_type: "queues".to_string(),
                resource_name: queue_name.to_string(),
            };

            ResourcePermissionsHelper::apply_azure_resource_scoped_permissions(
                ctx,
                &config.id,
                queue_name,
                resource_scope,
                "Queue",
                "queue",
            )
            .await?;
        }

        info!(resource_id = %config.id(), "Successfully applied resource-scoped permissions");

        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: None,
        })
    }

    fn needs_update(&self, ctx: &ResourceControllerContext<'_>) -> Result<bool> {
        let queue = ctx.desired_resource_config::<Queue>()?;
        Ok(super::may_change_queue_settings(ctx, &queue.id)
            && (self.dead_letter_write_started
                || desired_dead_letter(ctx, &queue).map(dead_letter_key) != self.dead_letter))
    }

    #[handler(
        state = Ready,
        on_failure = RefreshFailed,
        status = ResourceStatus::Running,
    )]
    async fn ready(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        let cfg = ctx.get_azure_config()?;
        let mgmt = ctx
            .service_provider
            .get_azure_service_bus_management_client(cfg)?;
        let q = ctx.desired_resource_config::<Queue>()?;
        let namespace = self.namespace_name.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Namespace not set in state".to_string(),
                resource_id: Some(q.id.clone()),
            })
        })?;
        let queue = self.queue_name.as_ref().unwrap();

        let resource_group =
            crate::infra_requirements::azure_utils::get_resource_group_name(&ctx.state)?;
        let queue_properties = mgmt
            .get_queue(resource_group, namespace.clone(), queue.clone())
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to get Service Bus queue during heartbeat".to_string(),
                resource_id: Some(q.id.clone()),
            })?;
        emit_azure_service_bus_queue_heartbeat(
            ctx,
            &q.id,
            namespace,
            queue,
            &crate::infra_requirements::azure_utils::get_resource_group_name(&ctx.state)?,
            queue_properties,
        );
        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: Some(Duration::from_secs(30)),
        })
    }

    // ─────────────── UPDATE FLOW ──────────────────────────────
    #[flow_entry(Update, from = [Ready, RefreshFailed])]
    #[handler(
        state = UpdateStart,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_start(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        self.prepare_dead_letter(ctx)?;
        Ok(HandlerAction::Continue {
            state: ApplyingDeadLetterUpdate,
            suggested_delay: None,
        })
    }

    #[handler(state = ApplyingDeadLetterUpdate, on_failure = UpdateFailed, status = ResourceStatus::Updating)]
    async fn applying_dead_letter_update(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        self.apply_dead_letter(ctx).await?;
        let config = ctx.desired_resource_config::<Queue>()?;
        info!(id=%config.id, "Azure Queue updated");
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
    async fn delete_start(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        let cfg = ctx.get_azure_config()?;
        let mgmt = ctx
            .service_provider
            .get_azure_service_bus_management_client(cfg)?;
        let config = ctx.desired_resource_config::<Queue>()?;
        if let (Some(ns), Some(qn)) = (&self.namespace_name, &self.queue_name) {
            let resource_group =
                crate::infra_requirements::azure_utils::get_resource_group_name(&ctx.state)?;
            match mgmt
                .delete_queue(resource_group, ns.clone(), qn.clone())
                .await
            {
                Ok(_) => info!(queue=%qn, "Azure Service Bus queue deleted"),
                Err(error)
                    if matches!(
                        error.error,
                        Some(alien_client_core::ErrorData::RemoteResourceNotFound { .. })
                    ) =>
                {
                    info!(queue=%qn, "Azure Service Bus queue was already deleted");
                }
                Err(error) => {
                    return Err(error.context(ErrorData::CloudPlatformError {
                        message: format!("Failed to delete Service Bus queue '{qn}'"),
                        resource_id: Some(config.id.clone()),
                    }));
                }
            }
        }
        self.namespace_name = None;
        self.queue_name = None;
        Ok(HandlerAction::Continue {
            state: Deleted,
            suggested_delay: None,
        })
    }

    terminal_state!(
        state = CreateFailed,
        status = ResourceStatus::ProvisionFailed
    );
    terminal_state!(state = UpdateFailed, status = ResourceStatus::UpdateFailed);
    terminal_state!(state = DeleteFailed, status = ResourceStatus::DeleteFailed);
    terminal_state!(
        state = RefreshFailed,
        status = ResourceStatus::RefreshFailed
    );
    terminal_state!(state = Deleted, status = ResourceStatus::Deleted);

    fn build_outputs(&self) -> Option<ResourceOutputs> {
        if let (Some(ns), Some(qn)) = (&self.namespace_name, &self.queue_name) {
            Some(ResourceOutputs::new(QueueOutputs {
                queue_name: qn.clone(),
                identifier: Some(format!("{}/{}", ns, qn)),
            }))
        } else {
            None
        }
    }

    fn get_binding_params(&self) -> Result<Option<serde_json::Value>> {
        use alien_core::bindings::{BindingValue, QueueBinding};
        if let (Some(ns), Some(qn)) = (&self.namespace_name, &self.queue_name) {
            let binding = QueueBinding::service_bus(
                BindingValue::value(ns.clone()),
                BindingValue::value(qn.clone()),
            );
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

impl AzureQueueController {
    /// Records the intent to write the dead-letter settings. No cloud call: the state is saved
    /// when this step returns, and only the next step sends the write.
    fn prepare_dead_letter(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<()> {
        let queue = ctx.desired_resource_config::<Queue>()?;
        // An update entered for another reason on a setup-owned queue must not write it.
        if !super::may_change_queue_settings(ctx, &queue.id) {
            return Ok(());
        }
        if self.dead_letter_write_started
            || desired_dead_letter(ctx, &queue).map(dead_letter_key) != self.dead_letter
        {
            self.dead_letter_write_started = true;
        }
        Ok(())
    }

    /// Writes the dead-letter settings from the desired stack when an intent is recorded.
    async fn apply_dead_letter(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<()> {
        let config = ctx.desired_resource_config::<Queue>()?;
        let desired = desired_dead_letter(ctx, &config);
        if self.dead_letter_write_started && super::may_change_queue_settings(ctx, &config.id) {
            let cfg = ctx.get_azure_config()?;
            let mgmt = ctx
                .service_provider
                .get_azure_service_bus_management_client(cfg)?;
            let namespace = self.namespace_name.clone().ok_or_else(|| {
                AlienError::new(ErrorData::ResourceConfigInvalid {
                    message: "Namespace not set in state".to_string(),
                    resource_id: Some(config.id.clone()),
                })
            })?;
            let queue_name = self.queue_name.clone().ok_or_else(|| {
                AlienError::new(ErrorData::ResourceConfigInvalid {
                    message: "Queue name not set in state".to_string(),
                    resource_id: Some(config.id.clone()),
                })
            })?;
            let resource_group =
                crate::infra_requirements::azure_utils::get_resource_group_name(&ctx.state)?;
            // Read the queue first so a change touches only the dead-letter settings.
            let mut properties = mgmt
                .get_queue(
                    resource_group.clone(),
                    namespace.clone(),
                    queue_name.clone(),
                )
                .await
                .context(ErrorData::CloudPlatformError {
                    message: format!("Failed to read Service Bus queue '{queue_name}'"),
                    resource_id: Some(config.id.clone()),
                })?
                .properties
                .unwrap_or_default();
            // Read-only fields are not part of a write.
            properties.accessed_at = None;
            properties.created_at = None;
            properties.updated_at = None;
            properties.count_details = None;
            properties.message_count = None;
            properties.size_in_bytes = None;
            match &desired {
                Some((target, max_attempts)) => {
                    properties.forward_dead_lettered_messages_to = Some(target.clone());
                    properties.max_delivery_count = Some(*max_attempts as i32);
                }
                None => {
                    // Removing the setting returns the queue to the service default of 10.
                    properties.forward_dead_lettered_messages_to = None;
                    properties.max_delivery_count = Some(AZURE_DEFAULT_MAX_DELIVERY_COUNT);
                }
            }
            mgmt.create_or_update_queue(resource_group, namespace, queue_name.clone(), properties)
                .await
                .context(ErrorData::CloudPlatformError {
                    message: format!("Failed to update Service Bus queue '{queue_name}'"),
                    resource_id: Some(config.id.clone()),
                })?;
            self.dead_letter = desired.map(dead_letter_key);
            self.dead_letter_write_started = false;
        }
        Ok(())
    }
}

fn emit_azure_service_bus_queue_heartbeat(
    ctx: &ResourceControllerContext<'_>,
    resource_id: &str,
    namespace_name: &str,
    queue_name: &str,
    resource_group: &str,
    queue: SbQueue,
) {
    let properties = queue.properties.unwrap_or_default();
    let count_details = properties.count_details.clone().unwrap_or_default();
    let active_message_count = nonnegative_i64_to_u64(count_details.active_message_count);
    let dead_letter_message_count = nonnegative_i64_to_u64(count_details.dead_letter_message_count);
    let scheduled_message_count = nonnegative_i64_to_u64(count_details.scheduled_message_count);
    let transfer_message_count = nonnegative_i64_to_u64(count_details.transfer_message_count);
    let transfer_dead_letter_message_count =
        nonnegative_i64_to_u64(count_details.transfer_dead_letter_message_count);
    let name = queue.name.unwrap_or_else(|| queue_name.to_string());

    ctx.emit_heartbeat(ResourceHeartbeat {
        deployment_id: None,
        resource_id: resource_id.to_string(),
        resource_type: Queue::RESOURCE_TYPE,
        controller_platform: Platform::Azure,
        backend: HeartbeatBackend::Azure,
        observed_at: Utc::now(),
        data: ResourceHeartbeatData::Queue(QueueHeartbeatData::AzureServiceBus(
            AzureServiceBusQueueHeartbeatData {
                status: QueueHeartbeatStatus {
                    health: ObservedHealth::Healthy,
                    lifecycle: ProviderLifecycleState::Running,
                    message: Some(format!(
                        "Azure Service Bus queue '{}' metadata is reachable",
                        queue_name
                    )),
                    stale: false,
                    partial: false,
                    collection_issues: vec![],
                },
                name,
                namespace_name: namespace_name.to_string(),
                resource_group: Some(resource_group.to_string()),
                resource_id: queue.id,
                endpoint: Some(format!("{}/{}", namespace_name, queue_name)),
                queue_status: properties.status.map(|status| status.to_string()),
                lock_duration: properties.lock_duration,
                max_delivery_count: nonnegative_i32_to_u32(properties.max_delivery_count),
                requires_duplicate_detection: properties.requires_duplicate_detection,
                duplicate_detection_history_time_window: properties
                    .duplicate_detection_history_time_window,
                requires_session: properties.requires_session,
                dead_lettering_on_message_expiration: properties
                    .dead_lettering_on_message_expiration,
                forward_dead_lettered_messages_to: properties.forward_dead_lettered_messages_to,
                forward_to: properties.forward_to,
                default_message_time_to_live: properties.default_message_time_to_live,
                auto_delete_on_idle: properties.auto_delete_on_idle,
                enable_batched_operations: properties.enable_batched_operations,
                enable_express: properties.enable_express,
                enable_partitioning: properties.enable_partitioning,
                max_message_size_in_kilobytes: nonnegative_i64_to_u64(
                    properties.max_message_size_in_kilobytes,
                ),
                max_size_in_megabytes: nonnegative_i32_to_u32(properties.max_size_in_megabytes),
                message_count: nonnegative_i64_to_u64(properties.message_count),
                active_message_count,
                dead_letter_message_count,
                scheduled_message_count,
                transfer_message_count,
                transfer_dead_letter_message_count,
                size_in_bytes: nonnegative_i64_to_u64(properties.size_in_bytes),
                accessed_at: properties.accessed_at,
                created_at: properties.created_at,
                updated_at: properties.updated_at,
            },
        )),
        raw: vec![],
    });
}

fn nonnegative_i64_to_u64(value: Option<i64>) -> Option<u64> {
    value.and_then(|value| u64::try_from(value).ok())
}

fn nonnegative_i32_to_u32(value: Option<i32>) -> Option<u32> {
    value.and_then(|value| u32::try_from(value).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::controller_test::SingleControllerExecutor;
    use crate::core::MockPlatformServiceProvider;
    use alien_azure_clients::authorization::MockAuthorizationApi;
    use alien_azure_clients::service_bus::MockServiceBusManagementApi;
    use alien_core::{Platform, Queue, ResourceStatus};
    use std::sync::Arc;

    fn with_dead_letter(max_attempts: u32) -> Queue {
        let mut queue = Queue::new("work".into()).build();
        queue.dead_letter = Some(
            alien_core::QueueDeadLetter::builder()
                .queue(ResourceRef::new(Queue::RESOURCE_TYPE, "failed"))
                .max_attempts(max_attempts)
                .build(),
        );
        queue
    }

    #[tokio::test]
    async fn dead_letter_is_added_and_removed_in_place_keeping_other_settings() {
        let written: Arc<
            std::sync::Mutex<Vec<alien_azure_clients::models::queue::SbQueueProperties>>,
        > = Default::default();
        let mut mgmt = MockServiceBusManagementApi::new();
        mgmt.expect_get_queue().returning(|_, _, _| {
            Ok(SbQueue {
                properties: Some(alien_azure_clients::models::queue::SbQueueProperties {
                    lock_duration: Some("PT5M".into()),
                    max_delivery_count: Some(10),
                    message_count: Some(3),
                    ..Default::default()
                }),
                ..Default::default()
            })
        });
        let sink = written.clone();
        mgmt.expect_create_or_update_queue()
            .returning(move |_, _, _, properties| {
                sink.lock().unwrap().push(properties);
                Ok(SbQueue::default())
            });
        let mgmt = Arc::new(mgmt);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_azure_service_bus_management_client()
            .returning(move |_| Ok(mgmt.clone()));
        let mut run = SingleControllerExecutor::builder()
            .resource(Queue::new("work".into()).build())
            .controller(AzureQueueController {
                state: AzureQueueState::Ready,
                namespace_name: Some("test-bus".into()),
                queue_name: Some("test-work".into()),
                ..Default::default()
            })
            .platform(Platform::Azure)
            .service_provider(Arc::new(provider))
            .with_test_dependencies()
            .with_stack_resource(
                Queue::new("failed".into()).build(),
                alien_core::ResourceLifecycle::Live,
            )
            .build()
            .await
            .unwrap();
        assert!(!run.needs_update().unwrap());

        *run.desired_resource_config_mut("work").unwrap() =
            alien_core::Resource::new(with_dead_letter(7));
        assert!(run.needs_update().unwrap());
        run.update(with_dead_letter(7)).unwrap();
        run.run_until_terminal().await.unwrap();
        assert!(!run.needs_update().unwrap());
        {
            let written = written.lock().unwrap();
            assert_eq!(written.len(), 1);
            assert_eq!(
                written[0].forward_dead_lettered_messages_to.as_deref(),
                Some("test-failed")
            );
            assert_eq!(written[0].max_delivery_count, Some(7));
            assert_eq!(written[0].lock_duration.as_deref(), Some("PT5M"));
            assert_eq!(
                written[0].message_count, None,
                "read-only fields are not sent"
            );
        }

        let plain = Queue::new("work".into()).build();
        *run.desired_resource_config_mut("work").unwrap() =
            alien_core::Resource::new(plain.clone());
        assert!(run.needs_update().unwrap());
        run.update(plain).unwrap();
        run.run_until_terminal().await.unwrap();
        let written = written.lock().unwrap();
        assert_eq!(written[1].forward_dead_lettered_messages_to, None);
        assert_eq!(written[1].max_delivery_count, Some(10));
    }

    /// Service Bus applies the write but the response is lost; the setting is removed before
    /// the retry. The recorded setting is still empty, yet the applied one must be cleared.
    #[tokio::test]
    async fn a_dead_letter_write_with_a_lost_response_is_cleared_when_the_setting_is_removed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        type Props = alien_azure_clients::models::queue::SbQueueProperties;
        let cloud: Arc<std::sync::Mutex<Props>> = Arc::new(std::sync::Mutex::new(Props {
            max_delivery_count: Some(10),
            ..Default::default()
        }));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut mgmt = MockServiceBusManagementApi::new();
        let view = cloud.clone();
        mgmt.expect_get_queue().returning(move |_, _, _| {
            Ok(SbQueue {
                properties: Some(view.lock().unwrap().clone()),
                ..Default::default()
            })
        });
        let (stored, counted) = (cloud.clone(), calls.clone());
        mgmt.expect_create_or_update_queue()
            .returning(move |_, _, _, properties| {
                *stored.lock().unwrap() = properties;
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(AlienError::new(
                        alien_client_core::ErrorData::RemoteServiceUnavailable {
                            message: "response lost after the write".into(),
                        },
                    ));
                }
                Ok(SbQueue::default())
            });
        let mgmt = Arc::new(mgmt);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_azure_service_bus_management_client()
            .returning(move |_| Ok(mgmt.clone()));
        let plain = Queue::new("work".into()).build();
        let mut run = SingleControllerExecutor::builder()
            .resource(plain.clone())
            .controller(AzureQueueController {
                state: AzureQueueState::Ready,
                namespace_name: Some("test-bus".into()),
                queue_name: Some("test-work".into()),
                ..Default::default()
            })
            .platform(Platform::Azure)
            .service_provider(Arc::new(provider))
            .with_test_dependencies()
            .with_stack_resource(
                Queue::new("failed".into()).build(),
                alien_core::ResourceLifecycle::Live,
            )
            .build()
            .await
            .unwrap();
        *run.desired_resource_config_mut("work").unwrap() =
            alien_core::Resource::new(with_dead_letter(7));
        run.update(with_dead_letter(7)).unwrap();
        while calls.load(Ordering::SeqCst) == 0 {
            let _ = run.step().await;
        }
        assert_eq!(
            cloud
                .lock()
                .unwrap()
                .forward_dead_lettered_messages_to
                .as_deref(),
            Some("test-failed"),
            "the lost write was applied"
        );

        *run.desired_resource_config_mut("work").unwrap() =
            alien_core::Resource::new(plain.clone());
        run.run_until_terminal().await.unwrap();
        if run.needs_update().unwrap() {
            run.update(plain).unwrap();
            run.run_until_terminal().await.unwrap();
        }
        let cloud = cloud.lock().unwrap();
        assert_eq!(cloud.forward_dead_lettered_messages_to, None);
        assert_eq!(cloud.max_delivery_count, Some(10));
        assert!(!run.needs_update().unwrap());
    }

    type Props = alien_azure_clients::models::queue::SbQueueProperties;

    fn recording_provider(
        cloud: Arc<std::sync::Mutex<Props>>,
        puts: Arc<std::sync::Mutex<Vec<Props>>>,
    ) -> Arc<MockPlatformServiceProvider> {
        let mut mgmt = MockServiceBusManagementApi::new();
        mgmt.expect_create_or_update_namespace()
            .returning(|_, _, _| {
                Ok(alien_azure_clients::models::queue_namespace::SbNamespace {
                    location: "eastus".to_string(),
                    tags: std::collections::HashMap::new(),
                    id: None,
                    name: None,
                    type_: None,
                    properties: None,
                    sku: None,
                    system_data: None,
                    identity: None,
                })
            });
        let view = cloud.clone();
        mgmt.expect_get_queue().returning(move |_, _, _| {
            Ok(SbQueue {
                properties: Some(view.lock().unwrap().clone()),
                ..Default::default()
            })
        });
        mgmt.expect_create_or_update_queue()
            .returning(move |_, _, _, properties| {
                puts.lock().unwrap().push(properties.clone());
                *cloud.lock().unwrap() = properties;
                Ok(SbQueue::default())
            });
        setup_mock_provider(Arc::new(mgmt))
    }

    /// The manager stopped after Service Bus applied the write: the saved state has the intent
    /// but no recorded setting. Removing the setting must still clear it in the cloud.
    #[tokio::test]
    async fn a_saved_write_intent_with_nothing_recorded_clears_the_settings() {
        let cloud = Arc::new(std::sync::Mutex::new(Props {
            forward_dead_lettered_messages_to: Some("test-failed".into()),
            max_delivery_count: Some(7),
            ..Default::default()
        }));
        let puts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let plain = Queue::new("work".into()).build();
        let mut run = SingleControllerExecutor::builder()
            .resource(plain.clone())
            .controller(AzureQueueController {
                state: AzureQueueState::Ready,
                namespace_name: Some("test-bus".into()),
                queue_name: Some("test-work".into()),
                dead_letter_write_started: true,
                ..Default::default()
            })
            .platform(Platform::Azure)
            .service_provider(recording_provider(cloud.clone(), puts.clone()))
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        assert!(
            run.needs_update().unwrap(),
            "a saved intent asks for an update"
        );
        run.update(plain).unwrap();
        run.run_until_terminal().await.unwrap();
        let cloud = cloud.lock().unwrap();
        assert_eq!(cloud.forward_dead_lettered_messages_to, None);
        assert_eq!(cloud.max_delivery_count, Some(10));
        drop(cloud);
        assert!(!run.needs_update().unwrap());
    }

    /// The manager stopped inside the applying step after Service Bus applied the write, and a
    /// release without the setting landed before the resume: the saved state is that step with
    /// the intent set and nothing recorded. The settings are cleared.
    async fn resumed_in(state: AzureQueueState) -> Props {
        let cloud = Arc::new(std::sync::Mutex::new(Props {
            forward_dead_lettered_messages_to: Some("test-failed".into()),
            max_delivery_count: Some(7),
            ..Default::default()
        }));
        let puts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut run = SingleControllerExecutor::builder()
            .resource(Queue::new("work".into()).build())
            .controller(AzureQueueController {
                state,
                namespace_name: Some("test-bus".into()),
                queue_name: Some("test-work".into()),
                dead_letter_write_started: true,
                ..Default::default()
            })
            .platform(Platform::Azure)
            .service_provider(recording_provider(cloud.clone(), puts))
            .with_test_dependencies()
            .build()
            .await
            .unwrap();
        run.run_until_terminal().await.unwrap();
        let props = cloud.lock().unwrap().clone();
        props
    }

    /// This pins existing behaviour: it passes without the intent-then-write change.
    #[tokio::test]
    async fn a_resume_in_the_update_applying_step_clears_the_settings() {
        let cloud = resumed_in(AzureQueueState::ApplyingDeadLetterUpdate).await;
        assert_eq!(cloud.forward_dead_lettered_messages_to, None);
        assert_eq!(cloud.max_delivery_count, Some(10));
    }

    /// This pins existing behaviour: it passes without the intent-then-write change.
    #[tokio::test]
    async fn a_resume_in_the_create_applying_step_clears_the_settings() {
        let cloud = resumed_in(AzureQueueState::ApplyingDeadLetter).await;
        assert_eq!(cloud.forward_dead_lettered_messages_to, None);
        assert_eq!(cloud.max_delivery_count, Some(10));
    }

    /// An update on an imported setup-owned queue whose desired stack declares a dead letter, with
    /// nothing recorded and no intent saved (a queue that predates the setting), writes nothing
    /// at runtime.
    #[tokio::test]
    async fn an_update_on_a_setup_owned_queue_never_writes_the_dead_letter_settings() {
        let cloud = Arc::new(std::sync::Mutex::new(Props::default()));
        let puts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let desired = with_dead_letter(7);
        let mut run = SingleControllerExecutor::builder()
            .resource(desired.clone())
            .controller(AzureQueueController {
                state: AzureQueueState::Ready,
                namespace_name: Some("test-bus".into()),
                queue_name: Some("test-work".into()),
                ..Default::default()
            })
            .platform(Platform::Azure)
            .resource_lifecycle(alien_core::ResourceLifecycle::Frozen)
            .initial_setup_authority(alien_core::InitialSetupAuthority::ImportedHandoff)
            .service_provider(recording_provider(cloud, puts.clone()))
            .with_test_dependencies()
            .with_stack_resource(
                Queue::new("failed".into()).build(),
                alien_core::ResourceLifecycle::Frozen,
            )
            .build()
            .await
            .unwrap();
        run.update(desired).unwrap();
        run.run_until_terminal().await.unwrap();
        assert!(puts.lock().unwrap().is_empty());
    }

    /// The create request never carries the dead-letter settings: a retried create (response
    /// lost) cannot overwrite a setting that a later release removed. The settings are written
    /// by the separate intent-then-write step.
    #[tokio::test]
    async fn create_sends_no_dead_letter_settings_and_writes_them_in_their_own_step() {
        let cloud = Arc::new(std::sync::Mutex::new(Props::default()));
        let puts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut run = SingleControllerExecutor::builder()
            .resource(with_dead_letter(7))
            .controller(AzureQueueController::default())
            .platform(Platform::Azure)
            .service_provider(recording_provider(cloud.clone(), puts.clone()))
            .with_test_dependencies()
            .with_stack_resource(
                Queue::new("failed".into()).build(),
                alien_core::ResourceLifecycle::Live,
            )
            .build()
            .await
            .unwrap();
        run.run_until_terminal().await.unwrap();
        assert_eq!(run.status(), ResourceStatus::Running);
        let puts = puts.lock().unwrap();
        assert_eq!(puts.len(), 2, "one create, one dead-letter write");
        assert_eq!(puts[0].forward_dead_lettered_messages_to, None);
        assert_eq!(puts[0].max_delivery_count, None);
        assert_eq!(
            puts[1].forward_dead_lettered_messages_to.as_deref(),
            Some("test-failed")
        );
        assert_eq!(puts[1].max_delivery_count, Some(7));
        drop(puts);
        assert!(!run.needs_update().unwrap());
    }

    #[tokio::test]
    async fn storage_notifications_never_churn_queue_ingress() {
        for notifying in [false, true] {
            let queue = Queue::new("work".into()).build();
            let mut storage = alien_core::Storage::new("uploads".into()).build();
            if notifying {
                storage.notifications.push(
                    alien_core::StorageNotification::builder()
                        .queue((&queue).into())
                        .build(),
                );
            }
            let mut mgmt = MockServiceBusManagementApi::new();
            mgmt.expect_get_queue()
                .times(1)
                .returning(|_, _, _| Ok(SbQueue::default()));
            let mgmt = Arc::new(mgmt);
            let mut provider = MockPlatformServiceProvider::new();
            provider
                .expect_get_azure_service_bus_management_client()
                .returning(move |_| Ok(mgmt.clone()));
            // Any IAM call or mutation is an unexpected mock call and fails.
            let mut run = SingleControllerExecutor::builder()
                .resource(queue)
                .controller(AzureQueueController {
                    state: AzureQueueState::Ready,
                    namespace_name: Some("test-bus".into()),
                    queue_name: Some("test-work".into()),
                    ..Default::default()
                })
                .platform(Platform::Azure)
                .service_provider(Arc::new(provider))
                .with_test_dependencies()
                .with_stack_resource(storage, alien_core::ResourceLifecycle::Live)
                .build()
                .await
                .unwrap();
            assert!(!run.needs_update().unwrap());
            run.step().await.unwrap();
            assert_eq!(run.status(), ResourceStatus::Running);
            assert!(!run.needs_update().unwrap());
        }
    }

    fn setup_mock_mgmt() -> Arc<MockServiceBusManagementApi> {
        let mut mock = MockServiceBusManagementApi::new();
        mock.expect_create_or_update_namespace()
            .returning(|_, _, _| {
                Ok(alien_azure_clients::models::queue_namespace::SbNamespace {
                    location: "eastus".to_string(),
                    tags: std::collections::HashMap::new(),
                    id: None,
                    name: None,
                    type_: None,
                    properties: None,
                    sku: None,
                    system_data: None,
                    identity: None,
                })
            });
        mock.expect_create_or_update_queue()
            .returning(|_, _, _, _| Ok(alien_azure_clients::models::queue::SbQueue::default()));
        mock.expect_get_queue()
            .returning(|_, _, _| Ok(alien_azure_clients::models::queue::SbQueue::default()));
        mock.expect_delete_queue().returning(|_, _, _| Ok(()));
        Arc::new(mock)
    }

    fn setup_mock_provider(
        mock_mgmt: Arc<MockServiceBusManagementApi>,
    ) -> Arc<MockPlatformServiceProvider> {
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_azure_service_bus_management_client()
            .returning(move |_| Ok(mock_mgmt.clone()));

        // Mock authorization client for resource-scoped permissions
        provider
            .expect_get_azure_authorization_client()
            .returning(|_| Ok(Arc::new(MockAuthorizationApi::new())));

        Arc::new(provider)
    }

    #[tokio::test]
    async fn test_create_and_delete_servicebus_queue_succeeds() {
        let queue = Queue::new("azure-queue".to_string()).build();
        let mock_mgmt = setup_mock_mgmt();
        let mock_provider = setup_mock_provider(mock_mgmt);

        let mut executor = SingleControllerExecutor::builder()
            .resource(queue)
            .controller(AzureQueueController::default())
            .platform(Platform::Azure)
            .service_provider(mock_provider)
            .with_test_dependencies()
            .build()
            .await
            .unwrap();

        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Running);

        executor.delete().unwrap();
        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Deleted);
    }

    /// A denied queue delete is not success: the delete fails and the controller keeps the
    /// namespace and queue names for the retry.
    #[tokio::test]
    async fn denied_queue_delete_fails_and_keeps_the_queue() {
        let mut mgmt = MockServiceBusManagementApi::new();
        mgmt.expect_delete_queue().returning(|_, _, _| {
            Err(alien_error::AlienError::new(
                alien_client_core::ErrorData::RemoteAccessDenied {
                    resource_type: "Service Bus queue".to_string(),
                    resource_name: "azure-queue".to_string(),
                    message: "permission denied".to_string(),
                },
            ))
        });
        let mut executor = SingleControllerExecutor::builder()
            .resource(Queue::new("azure-queue".to_string()).build())
            .controller(AzureQueueController {
                state: AzureQueueState::DeleteStart,
                namespace_name: Some("namespace-1".to_string()),
                queue_name: Some("queue-1".to_string()),
                ..Default::default()
            })
            .platform(Platform::Azure)
            .service_provider(setup_mock_provider(Arc::new(mgmt)))
            .with_test_dependencies()
            .build()
            .await
            .unwrap();

        executor.step().await.expect_err("the denial is returned");
        let state = executor.internal_state::<AzureQueueController>().unwrap();
        assert_eq!(state.namespace_name.as_deref(), Some("namespace-1"));
        assert_eq!(state.queue_name.as_deref(), Some("queue-1"));
    }
}
