use alien_error::AlienErrorData;
use serde::{Deserialize, Serialize};

/// Errors related to local platform services.
#[derive(Debug, Clone, AlienErrorData, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorData {
    /// The selected Docker configuration cannot be used.
    #[error(
        code = "DOCKER_CONFIGURATION_INVALID",
        message = "Docker configuration is invalid: {message}",
        retryable = "false",
        internal = "false"
    )]
    DockerConfigurationInvalid { message: String },

    /// The selected endpoint requires an unavailable transport.
    #[error(
        code = "DOCKER_TRANSPORT_UNSUPPORTED",
        message = "Docker transport '{transport}' is unsupported: {message}",
        retryable = "false",
        internal = "false"
    )]
    DockerTransportUnsupported { transport: String, message: String },

    /// Failed to create or access local directory.
    #[error(
        code = "LOCAL_DIRECTORY_ERROR",
        message = "Failed to {operation} directory '{path}': {reason}",
        retryable = "false",
        internal = "false"
    )]
    LocalDirectoryError {
        /// Directory path that failed
        path: String,
        /// Operation that was attempted (create, read, write, delete)
        operation: String,
        /// Reason for the failure
        reason: String,
    },

    /// The release carries no build of this resource for the host.
    #[error(
        code = "LOCAL_HOST_BINARY_MISMATCH",
        message = "release has no {host} build of {resource_kind} \"{resource_id}\" (image is {image})",
        retryable = "false",
        internal = "false"
    )]
    HostBinaryMismatch {
        /// The host's build target, for example `darwin-arm64`
        host: String,
        /// `daemon` or `worker`
        resource_kind: String,
        /// Resource identifier
        resource_id: String,
        /// Platform the extracted entrypoint was built for, for example `linux/arm64`
        image: String,
    },

    /// Failed to start or manage a local process.
    #[error(
        code = "LOCAL_PROCESS_ERROR",
        message = "Failed to {operation} process '{process_id}': {reason}",
        retryable = "true",
        internal = "false"
    )]
    LocalProcessError {
        /// Process identifier
        process_id: String,
        /// Operation that was attempted (start, stop, query)
        operation: String,
        /// Reason for the failure
        reason: String,
    },

    /// The host cannot execute an available native PostgreSQL runtime.
    #[error(
        code = "LOCAL_POSTGRES_RUNTIME_UNAVAILABLE",
        message = "Cannot run local PostgreSQL: {reason}",
        retryable = "false",
        internal = "false"
    )]
    LocalPostgresRuntimeUnavailable {
        /// Unsupported host or failed runtime identification.
        reason: String,
    },

    /// An initialized local cluster would be opened with a different server ABI.
    #[error(
        code = "LOCAL_POSTGRES_RUNTIME_CHANGED",
        message = "Local PostgreSQL '{resource_id}' at '{data_dir}' was initialized for {previous_target}, but this host selected {selected_target}. Use its previous runtime to export the database, then restore into a new local database",
        retryable = "false",
        internal = "false"
    )]
    LocalPostgresRuntimeChanged {
        /// Local database resource.
        resource_id: String,
        /// Existing data that has not been opened or migrated.
        data_dir: String,
        /// Runtime that last owned the data.
        previous_target: String,
        /// Runtime selected on this host.
        selected_target: String,
    },

    /// No free ports available for service allocation.
    #[error(
        code = "NO_FREE_PORTS",
        message = "No free ports available for service '{service_name}'",
        retryable = "true",
        internal = "false"
    )]
    NoFreePorts {
        /// Name of the service that needed a port
        service_name: String,
    },

    /// Failed to start or manage local registry server.
    #[error(
        code = "LOCAL_REGISTRY_ERROR",
        message = "Failed to {operation} registry '{registry_id}': {reason}",
        retryable = "true",
        internal = "false"
    )]
    LocalRegistryError {
        /// Registry identifier
        registry_id: String,
        /// Operation that was attempted (start, stop, query)
        operation: String,
        /// Reason for the failure
        reason: String,
    },

    /// Failed to access or update bindings store.
    #[error(
        code = "BINDINGS_STORE_ERROR",
        message = "Failed to {operation} binding '{binding_id}': {reason}",
        retryable = "false",
        internal = "false"
    )]
    BindingsStoreError {
        /// Binding identifier
        binding_id: String,
        /// Operation that was attempted (get, set, remove)
        operation: String,
        /// Reason for the failure
        reason: String,
    },

    /// Binding not found in bindings store.
    #[error(
        code = "BINDING_NOT_FOUND",
        message = "Binding '{binding_id}' not found in bindings store",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    BindingNotFound {
        /// Binding identifier that was not found
        binding_id: String,
    },

    /// Failed to open or access a local database.
    #[error(
        code = "LOCAL_DATABASE_ERROR",
        message = "Failed to {operation} database '{database_path}': {reason}",
        retryable = "true",
        internal = "false"
    )]
    LocalDatabaseError {
        /// Path to the database
        database_path: String,
        /// Operation that was attempted (open, close, read, write)
        operation: String,
        /// Reason for the failure
        reason: String,
    },

    /// Service resource not found.
    #[error(
        code = "SERVICE_RESOURCE_NOT_FOUND",
        message = "Service resource '{resource_id}' of type '{resource_type}' not found",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    ServiceResourceNotFound {
        /// Resource identifier
        resource_id: String,
        /// Type of resource (worker, registry, etc.)
        resource_type: String,
    },

    /// Service already exists with the same ID.
    #[error(
        code = "SERVICE_RESOURCE_ALREADY_EXISTS",
        message = "Service resource '{resource_id}' of type '{resource_type}' already exists",
        retryable = "false",
        internal = "false"
    )]
    ServiceResourceAlreadyExists {
        /// Resource identifier
        resource_id: String,
        /// Type of resource (worker, registry, etc.)
        resource_type: String,
    },

    /// Failed to load runtime configuration file.
    #[error(
        code = "RUNTIME_CONFIG_LOAD_FAILED",
        message = "Failed to load runtime configuration for worker '{worker_id}' from '{config_path}': {reason}",
        retryable = "false",
        internal = "false"
    )]
    RuntimeConfigLoadFailed {
        /// Worker identifier
        worker_id: String,
        /// Path to the configuration file
        config_path: String,
        /// Reason for the failure
        reason: String,
    },

    /// Failed to build or apply runtime configuration.
    #[error(
        code = "RUNTIME_CONFIG_INVALID",
        message = "Invalid runtime configuration for worker '{worker_id}': {reason}",
        retryable = "false",
        internal = "false"
    )]
    RuntimeConfigInvalid {
        /// Worker identifier
        worker_id: String,
        /// Reason why the configuration is invalid
        reason: String,
    },

    /// Failed to parse network address.
    #[error(
        code = "ADDRESS_PARSE_FAILED",
        message = "Failed to parse address '{address}' for {service_type} '{service_id}': {reason}",
        retryable = "false",
        internal = "false"
    )]
    AddressParseFailed {
        /// Service identifier (worker ID, etc.)
        service_id: String,
        /// Type of service (worker, registry, etc.)
        service_type: String,
        /// The address that failed to parse
        address: String,
        /// Parse error details
        reason: String,
    },

    /// Runtime configuration file not found at expected location.
    #[error(
        code = "RUNTIME_CONFIG_NOT_FOUND",
        message = "Runtime configuration not found for worker '{worker_id}' at expected location: {expected_path}",
        retryable = "false",
        internal = "false"
    )]
    RuntimeConfigNotFound {
        /// Worker identifier
        worker_id: String,
        /// Expected path where config should exist
        expected_path: String,
    },

    /// Failed to connect to Docker daemon.
    #[error(
        code = "DOCKER_CONNECTION_FAILED",
        message = "Failed to connect to Docker daemon: {reason}",
        retryable = "false",
        internal = "false"
    )]
    DockerConnectionFailed {
        /// Reason for the failure
        reason: String,
    },

    /// This process does not serve the sandbox's route at that address yet: after a manager
    /// restart the sandbox's next tick serves it again.
    #[error(
        code = "SANDBOX_ROUTE_NOT_SERVED",
        message = "Sandbox '{sandbox}' has no route served at '{base_url}' in this process yet",
        retryable = "true",
        internal = "false"
    )]
    SandboxRouteNotServed {
        /// Sandbox whose route was expected
        sandbox: String,
        /// Address the route was expected at
        base_url: String,
    },

    /// Forwarding a sandbox's route to Docker's host gateway failed, for example because the
    /// gateway port is still held.
    #[error(
        code = "SANDBOX_ROUTE_FORWARD_FAILED",
        message = "Failed to forward sandbox route '{base_url}' to Docker's host gateway: {reason}",
        retryable = "true",
        internal = "false"
    )]
    SandboxRouteForwardFailed {
        /// Address of the route being forwarded
        base_url: String,
        /// Why the forward failed
        reason: String,
    },

    /// A sandbox session operation failed.
    #[error(
        code = "SANDBOX_SESSION_FAILED",
        message = "Sandbox session '{session_id}' failed during {operation}",
        retryable = "false",
        internal = "false"
    )]
    SandboxSessionFailed {
        /// Session the operation targeted
        session_id: String,
        /// What was being attempted
        operation: String,
    },

    /// Failed to create or manage Docker network.
    #[error(
        code = "DOCKER_NETWORK_ERROR",
        message = "Failed to {operation} Docker network '{network}': {reason}",
        retryable = "true",
        internal = "false"
    )]
    DockerNetworkError {
        /// Network name
        network: String,
        /// Operation that was attempted (create, inspect, remove)
        operation: String,
        /// Reason for the failure
        reason: String,
    },

    /// Failed to create, start, stop, or remove Docker container.
    #[error(
        code = "DOCKER_CONTAINER_ERROR",
        message = "Failed to {operation} Docker container '{container}': {reason}",
        retryable = "true",
        internal = "false"
    )]
    DockerContainerError {
        /// Container name or ID
        container: String,
        /// Operation that was attempted (create, start, stop, remove)
        operation: String,
        /// Reason for the failure
        reason: String,
    },

    /// Failed to create or manage Docker volume.
    #[error(
        code = "DOCKER_VOLUME_ERROR",
        message = "Failed to {operation} Docker volume '{volume}': {reason}",
        retryable = "true",
        internal = "false"
    )]
    DockerVolumeError {
        /// Volume name
        volume: String,
        /// Operation that was attempted (create, inspect, remove)
        operation: String,
        /// Reason for the failure
        reason: String,
    },

    /// No free ports available for container allocation.
    #[error(
        code = "NO_FREE_PORTS_AVAILABLE",
        message = "No free ports available for container allocation",
        retryable = "true",
        internal = "false"
    )]
    NoFreePortsAvailable,

    /// Container is not running.
    #[error(
        code = "CONTAINER_NOT_RUNNING",
        message = "Container '{container_id}' is not running",
        retryable = "true",
        internal = "false"
    )]
    ContainerNotRunning {
        /// Container ID
        container_id: String,
    },

    /// Trigger service failed to start or deliver events.
    #[error(
        code = "TRIGGER_SERVICE_ERROR",
        message = "Trigger service error for '{trigger_type}' trigger '{trigger_id}': {reason}",
        retryable = "true",
        internal = "false"
    )]
    TriggerServiceError {
        /// Type of trigger (queue, storage, cron)
        trigger_type: String,
        /// Trigger identifier (binding name or cron expression)
        trigger_id: String,
        /// Reason for the failure
        reason: String,
    },

    /// Invalid cron expression in trigger configuration.
    #[error(
        code = "INVALID_CRON_EXPRESSION",
        message = "Invalid cron expression '{expression}': {reason}",
        retryable = "false",
        internal = "false"
    )]
    InvalidCronExpression {
        /// The cron expression that failed to parse
        expression: String,
        /// Parse error details
        reason: String,
    },

    /// Generic local platform error.
    #[error(
        code = "LOCAL_PLATFORM_ERROR",
        message = "Local platform error: {message}",
        retryable = "false",
        internal = "true"
    )]
    Other {
        /// Human-readable description of the error
        message: String,
    },
}

pub type Result<T> = alien_error::Result<T, ErrorData>;
