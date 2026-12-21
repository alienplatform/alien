//! Alien Local Platform Services
//!
//! This crate provides service managers for running Alien applications on the local platform.
//! Services handle infrastructure provisioning (creating directories, starting processes, etc.)
//! while bindings in `alien-bindings` handle the actual resource operations.
//!
//! # Architecture
//!
//! Local platform follows the same controller pattern as cloud platforms:
//! - **Controllers** (in `alien-infra`) manage resource lifecycles through state machines
//! - **Service Managers** (this crate) handle low-level operations (like cloud APIs)
//! - **Bindings** (in `alien-bindings`) provide resource APIs to user code
//!
//! # Entry Point
//!
//! The main entry point is `LocalBindingsProvider::new(state_dir)` which:
//! - Creates all service managers
//! - Starts background tasks for auto-recovery
//! - Implements `BindingsProviderApi` for worker runtimes
//! - Provides manager accessors for controllers
//!
//! # Key Components
//!
//! - `LocalBindingsProvider` - Main entry point, implements `BindingsProviderApi`
//! - `LocalStorageManager` - Creates storage directories
//! - `LocalKvManager` - Creates KV database directories
//! - `LocalVaultManager` - Creates vault directories
//! - `LocalWorkerManager` - Manages worker runtime tasks with auto-recovery
//! - `LocalArtifactRegistryManager` - Manages OCI registry servers with auto-recovery
//!
//! # State Directory Structure
//!
//! All state is scoped by agent ID under `~/.alien-cli/<agent_id>/`:
//!
//! ```text
//! ~/.alien-cli/<agent_id>/
//! ├── state.json                      # Deployment state
//! ├── storage/
//! │   └── {resource_id}/              # Storage directory
//! ├── kv/
//! │   └── {resource_id}/              # KV database
//! ├── vault/
//! │   └── {resource_id}/              # Vault directory
//! ├── workers/
//! │   └── {worker_id}/
//! │       ├── metadata.json           # Recovery metadata
//! │       └── ...                     # Extracted OCI image
//! └── artifact_registry/
//!     └── {registry_id}/
//!         ├── metadata.json           # Recovery metadata
//!         └── ...                     # Registry data (blobs, manifests)
//! ```

mod artifact_registry_manager;
mod container_manager;
mod daemon_supervisor;
mod docker_connection;
mod docker_network;
pub use docker_connection::connect_docker;
mod error;
mod host_binary;
mod kv_manager;
mod local_bindings_provider;
mod postgres_manager;
mod postgres_runtime;
mod queue_manager;
mod queue_service;
mod redis_manager;
pub use queue_service::LocalQueueService;
mod sandbox_gateway;
mod sandbox_identity;
mod sandbox_interactive;
mod sandbox_manager;
mod sandbox_route;
mod storage_manager;
mod storage_notifications;
mod storage_watcher;
mod store_probe;
pub mod trigger_service;
mod vault_manager;
mod worker_manager;

pub use artifact_registry_manager::LocalArtifactRegistryManager;

pub use container_manager::{
    BindMount, ContainerConfig, ContainerInfo, ContainerMetadata, LocalContainerManager,
    LocalPublicEndpoint, LocalRuntimeStatus,
};
pub use daemon_supervisor::{DaemonExit, DaemonLaunchOptions};
pub use docker_network::{start_docker_bridge_proxy, start_docker_bridge_proxy_with_shutdown};
pub use error::{ErrorData, Result};
pub use kv_manager::LocalKvManager;
pub use local_bindings_provider::{merge_runtime_only_env, LocalBindingsProvider};
pub use postgres_manager::LocalPostgresManager;
pub use queue_manager::LocalQueueManager;
pub use redis_manager::{LocalRedisManager, RedisSpec, VALKEY_VERSION};
pub use sandbox_manager::{
    LocalSandboxManager, SandboxEgressMode, SandboxExecResult, SandboxLink, SandboxOutput,
    SandboxSessionConfig, SandboxSessionHandle,
};
pub use sandbox_route::SandboxRoute;
pub use storage_manager::LocalStorageManager;
pub use vault_manager::LocalVaultManager;
pub use worker_manager::{LocalWorkerManager, RuntimeOnlyBindingRef};
