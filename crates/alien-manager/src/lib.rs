//! alien-manager — control plane for Alien applications.
//!
//! Stores releases, deploys them to remote environments, dispatches commands
//! to running deployments, and forwards telemetry. Single binary, SQLite-backed,
//! no external dependencies.
//!
//! ## Single-Tenant Design
//!
//! OSS alien-manager is designed for **single-tenant** operation: one instance
//! manages one project. There is no workspace isolation or tenant boundary at
//! this layer. API keys (admin, deployment-group, deployment) assume a trusted
//! operator with full access to the project.
//!
//! Each provider below is a trait, so embedders that need different policy
//! (storage, telemetry, authn/authz, etc.) inject their own implementation via
//! the builder.
//!
//! ## Provider Architecture
//!
//! alien-manager uses trait-based providers for its core subsystems. Each has a
//! default implementation and can be replaced when embedding the server.
//!
//! ```rust,ignore
//! let server = AlienManagerBuilder::new(config)
//!     .deployment_store(my_deployment_store)
//!     .credential_resolver(my_credential_resolver)
//!     .telemetry_backend(my_telemetry_backend)
//!     .auth_validator(my_auth_validator)
//!     .build()
//!     .await?;
//!
//! server.start(addr).await?;
//! ```

pub mod auth;
pub mod bootstrap;
pub mod commands;
pub mod config;
mod credential_materialization;
pub mod error;
pub mod extension_bundles;
pub mod extension_controllers;
pub(crate) mod generated_inputs;
pub(crate) mod ids;
pub mod registry;
pub mod release_targeting;
pub mod standalone_config;
pub mod traits;

#[cfg(feature = "sqlite")]
pub mod stores;

#[cfg(feature = "openapi")]
pub mod api;
pub mod builder;
pub(crate) mod dev;
pub mod loops;
pub mod providers;
pub mod registry_access;
mod release_images;
pub mod routes;
pub mod server;
pub mod transports;
pub mod values;

// Re-export key types
pub use builder::AlienManagerBuilder;
pub use config::ManagerConfig;
pub use dev::LogBuffer;
pub use routes::RouterOptions;
pub use server::AlienManager;
pub use standalone_config::ManagerTomlConfig;
pub use traits::*;
