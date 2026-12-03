mod core;
mod registry_digest;
mod setup_owner;
pub use core::*;

mod error;
pub use error::*;

mod worker;
pub use worker::*;

mod daemon;
#[cfg(any(feature = "kubernetes", feature = "local"))]
pub use daemon::*;

mod email;
pub use email::*;
mod open_search;
pub use open_search::*;

mod storage;
pub use storage::*;

mod build;
pub use build::*;

mod artifact_registry;
pub use artifact_registry::*;

mod infra_requirements;
pub use infra_requirements::*;

mod service_account;
pub use service_account::*;

mod gcp_federation;

mod remote_stack_management;
pub use remote_stack_management::*;

mod signing_verifier;
pub use signing_verifier::*;

mod vault;
pub use vault::*;

mod network;
pub use network::*;

mod compute_cluster;
#[cfg(feature = "local")]
pub use compute_cluster::*;

mod sandbox;
// The module holds cloud controllers as well as the local one, and a caller outside this crate
// has to be able to name them to resolve a controller by type.
pub use sandbox::*;

pub mod setup_drift;
#[cfg(feature = "aws")]
pub use setup_drift::{hand_added_policies_under_new_boundary, HandAddedPolicy};
pub use setup_drift::{recorded_denials, setup_drift, AwsBoundaryInputs};
pub mod setup_scaffolding;

mod kubernetes_cluster;

#[cfg(feature = "kubernetes")]
mod kubernetes_cluster_heartbeat;
#[cfg(feature = "kubernetes")]
mod kubernetes_priority_events;
#[cfg(feature = "kubernetes")]
mod kubernetes_public_endpoint;
#[cfg(feature = "kubernetes")]
mod kubernetes_registry;
#[cfg(feature = "kubernetes")]
mod kubernetes_runtime_credentials;
#[cfg(any(feature = "kubernetes", feature = "gcp"))]
mod registry_pull;
#[cfg(feature = "kubernetes")]
pub use kubernetes_runtime_credentials::refresh_installed_credentials;
#[cfg(feature = "kubernetes")]
mod kubernetes_workload_heartbeat;

mod container;
#[cfg(any(feature = "kubernetes", feature = "local"))]
pub use container::*;

mod ai;
pub use ai::AwsAiController;
#[cfg(feature = "aws")]
pub use ai::AwsAiImporter;
#[cfg(feature = "azure")]
pub use ai::AzureAiController;
#[cfg(feature = "azure")]
pub use ai::AzureAiImporter;
#[cfg(feature = "gcp")]
pub use ai::GcpAiController;
#[cfg(feature = "gcp")]
pub use ai::GcpAiImporter;

mod kv;
#[cfg(feature = "aws")]
pub use kv::AwsKvImporter;
#[cfg(feature = "local")]
pub use kv::LocalKvController;
pub use kv::{
    protect_retained_kv, retained_kv_requires_runtime_protection, AwsKvController,
    AzureKvController, AzureKvImporter, GcpKvController, GcpKvImporter,
};

mod key;
pub use key::*;

mod postgres;
#[cfg(feature = "local")]
pub use postgres::LocalPostgresController;

mod redis;
#[cfg(feature = "local")]
pub use redis::LocalRedisController;

mod service_activation;
pub use service_activation::{
    AzureServiceActivationController, AzureServiceActivationImporter,
    GcpServiceActivationController, GcpServiceActivationImporter,
};

mod queue;

mod import;
pub use import::*;

pub mod step_protocol;

#[cfg(not(target_arch = "wasm32"))]
pub mod public_host;

#[cfg(not(target_arch = "wasm32"))]
pub mod extension_bundle;
#[cfg(not(target_arch = "wasm32"))]
mod extensions;
mod refusal;
#[cfg(not(target_arch = "wasm32"))]
pub use extensions::{run_hooks, DeploymentRegistries, HostRegistrations, LoadedExtensions};
#[cfg(not(target_arch = "wasm32"))]
mod modifiers;
#[cfg(not(target_arch = "wasm32"))]
pub use modifiers::{changes_for_review, record_terraform_changes, ExtensionChanges, Modifiers};

#[cfg(not(target_arch = "wasm32"))]
mod interceptors;
#[cfg(not(target_arch = "wasm32"))]
pub use interceptors::DeploymentInterceptors;

pub mod import_helpers;

#[cfg(feature = "aws")]
mod aws_importers;
#[cfg(feature = "azure")]
mod azure_importers;
#[cfg(feature = "gcp")]
mod gcp_importers;

mod remote_access_resolver;
pub use remote_access_resolver::*;
pub mod remote_bindings;

// Re-export from alien-client-config for backwards compatibility
pub use alien_client_config::ClientConfigExt;
pub use alien_core::{ClientConfig, ImpersonationConfig};

#[cfg(feature = "kubernetes")]
mod kubeconfig;
#[cfg(feature = "kubernetes")]
pub use kubeconfig::*;

// Test utilities
#[cfg(any(feature = "test-utils", doc, test))]
pub use core::controller_test;
#[cfg(any(feature = "test-utils", doc, test))]
pub use core::MockPlatformServiceProvider;

#[cfg(feature = "aws")]
pub use alien_aws_clients::AwsClientConfig;
#[cfg(feature = "azure")]
pub use alien_azure_clients::AzureClientConfig;
#[cfg(feature = "gcp")]
pub use alien_gcp_clients::GcpClientConfig;

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;
