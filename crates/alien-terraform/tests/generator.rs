//! End-to-end Terraform generator tests, organized by category.
//!
//! Mirrors the `executor_tests/` pattern from `alien-infra/src/core/`:
//! one module per concern, a shared `helpers` module for fixtures + the
//! multi-file snapshot helper. Each scenario produces ONE `.snap` file
//! containing every rendered file separated by `=== <path> ===` markers
//! so PR review can diff a complete module in one place.

mod generator {
    pub mod gcp_derived_grant_drift_tests;
    pub mod helpers;
    pub mod network_inputs_tests;
    pub mod protected_registration_tests;
    pub mod remote_kv_tests;
    pub mod remote_queue_tests;
    pub mod sandbox_live_declaration_tests;

    pub mod advanced_settings_overlay_tests;
    pub mod aws_boundary_size_tests;
    pub mod aws_bucket_lifecycle_parity_tests;
    pub mod aws_compute_tests;
    pub mod aws_daemon_secrets_reader_tests;
    pub mod aws_data_layer_tests;
    pub mod aws_flow_log_parity_tests;
    pub mod aws_full_stack_tests;
    pub mod aws_iam_coverage_tests;
    pub mod aws_identity_tests;
    pub mod aws_management_network_tests;
    pub mod aws_network_zone_tests;
    pub mod aws_role_policy_upgrade_tests;
    pub mod aws_workload_grant_parity_tests;
    pub mod azure_compute_tests;
    pub mod azure_data_layer_tests;
    pub mod azure_full_stack_tests;
    pub mod azure_identity_tests;
    pub mod azure_internet_gateway_tests;
    pub mod azure_internet_live_render;
    pub mod azure_kv_upgrade_tests;
    pub mod azure_profile_grant_tests;
    pub mod azure_protected_verifier_tests;
    pub mod azure_queue_grant_tests;
    pub mod azure_shared_grant_tests;
    pub mod azure_storage_settings_tests;
    pub mod boundary_tests;
    pub mod deployment_name_tests;
    pub mod enabled_queue_tests;
    pub mod enabled_storage_tests;
    pub mod enabled_tests;
    pub mod extension_identity_tests;
    pub mod gating_matrix_tests;
    pub mod gcp_compute_tests;
    pub mod gcp_data_layer_tests;
    pub mod gcp_full_stack_tests;
    pub mod gcp_identity_tests;
    pub mod gcp_internet_gateway_tests;
    pub mod gcp_protected_verifier_tests;
    pub mod k8s_overlay_tests;
    pub mod management_url_tests;
    pub mod queue_dead_letter_tests;
    pub mod secrets_vault_management_tests;
    pub mod setup_management_tests;
    pub mod stack_input_tests;
    pub mod storage_notifications_tests;
    pub mod terraform_1_9_tests;
    pub mod verified_setup_tests;
    pub mod white_label_tests;
}
