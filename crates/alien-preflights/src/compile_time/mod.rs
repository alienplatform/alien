//! Compile-time checks that validate stack configuration without requiring cloud access.
//! These checks can run during build time for early error detection.

pub mod allowed_user_resources;
pub mod aws_permissions_boundary_size;
pub mod capacity_group_profile;
pub mod compute_pool_data_disk;
pub mod container_lifecycle;
pub mod container_network_settings;
pub mod daemon_host_access_permissions;
#[cfg(feature = "runtime-checks")]
pub(crate) mod extension_identity_boundary;
pub mod external_bindings_required;
pub mod frozen_resource_lifecycle;
pub mod health_check_startup_timeout;
pub mod iam_inline_policy_size;
#[cfg(feature = "runtime-checks")]
pub(crate) mod iam_workload_aggregate;
pub mod kubernetes_workload_settings;
pub mod link_environment;
pub mod live_provision_permissions;
pub mod machines_container_public_endpoints;
pub mod machines_daemon_public_endpoints;
pub mod machines_resources;
pub mod network_required;
pub mod permission_profiles_exist;
pub mod permission_sets_exist;
pub mod public_worker_lifecycle;
pub mod queue_dead_letter;
pub mod redis_persistence;
pub mod resource_enabled_valid;
pub mod resource_id_pattern;
pub mod resource_name_length;
pub mod resource_references_exist;
pub mod sandbox_build_role_name;
pub mod sandbox_grants_placeable;
pub mod sandbox_image_permissions;
pub mod sandbox_links;
pub mod sandbox_platform_support;
pub mod sandbox_template_permissions;
pub mod service_account_impersonate_validation;
pub mod single_exposed_port_check;
pub mod single_queue_trigger;
pub mod stack_inputs;
pub mod storage_cors;
pub mod storage_lifecycle_rules;
pub mod storage_notifications;
pub mod trigger_edge_ownership;
pub mod unique_endpoint_host_labels;
pub mod unique_resources;
pub mod valid_resource_dependencies;
pub mod volume_backups;
pub mod worker_memory;

pub use allowed_user_resources::AllowedUserResourcesCheck;
pub use capacity_group_profile::CapacityGroupProfileCheck;
pub use compute_pool_data_disk::ComputePoolDataDiskCheck;
pub use container_lifecycle::ContainerLifecycleCheck;
pub use container_network_settings::ContainerNetworkSettingsCheck;
pub use daemon_host_access_permissions::DaemonHostAccessPermissionsCheck;
pub use external_bindings_required::ExternalBindingsRequiredCheck;
pub use frozen_resource_lifecycle::FrozenResourceLifecycleCheck;
pub use health_check_startup_timeout::HealthCheckStartupTimeoutCheck;
pub use iam_inline_policy_size::IamInlinePolicySizeCheck;
pub use kubernetes_workload_settings::KubernetesWorkloadSettingsCheck;
pub use link_environment::LinkEnvironmentCheck;
pub use live_provision_permissions::LiveProvisionPermissionsCheck;
pub use machines_container_public_endpoints::MachinesContainerPublicEndpointsCheck;
pub use machines_daemon_public_endpoints::MachinesDaemonPublicEndpointsCheck;
pub use machines_resources::MachinesResourcesCheck;
pub use network_required::{
    stack_requires_network, NetworkSettingsPlatformCheck, PublicSubnetsRequiredCheck,
};
pub use permission_profiles_exist::PermissionProfilesExistCheck;
pub use permission_sets_exist::PermissionSetsExistCheck;
pub use public_worker_lifecycle::PublicWorkerLifecycleCheck;
pub use queue_dead_letter::QueueDeadLetterCheck;
pub use redis_persistence::RedisPersistenceCheck;
pub use resource_enabled_valid::ResourceEnabledValidCheck;
pub use resource_id_pattern::ResourceIdPatternCheck;
pub use resource_name_length::ResourceNameLengthCheck;
pub use resource_references_exist::ResourceReferencesExistCheck;
pub use service_account_impersonate_validation::ServiceAccountImpersonateValidationCheck;
pub use single_exposed_port_check::SingleExposedPortCheck;
pub use single_queue_trigger::SingleQueueTriggerCheck;
pub use stack_inputs::{
    StackInputEnvironmentConflictsCheck, StackInputPlatformsCheck, StackInputsDefinitionCheck,
};
pub use storage_cors::StorageCorsCheck;
pub use storage_lifecycle_rules::StorageLifecycleRulesCheck;
pub use storage_notifications::StorageNotificationsCheck;
pub use trigger_edge_ownership::TriggerEdgeOwnershipCheck;
pub use unique_endpoint_host_labels::{
    endpoint_host_label_conflicts, UniqueEndpointHostLabelsCheck,
};
pub use unique_resources::UniqueResourcesCheck;
pub use valid_resource_dependencies::{
    validate_stack_dependencies, ValidResourceDependenciesCheck,
};
pub use volume_backups::VolumeBackupsCheck;
pub use worker_memory::WorkerMemoryCheck;

pub mod kubernetes_compute;
