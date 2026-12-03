mod common;

use alien_permissions::{
    generators::{
        gcp_runtime::{
            custom_role_description_names_prefix, GCP_CUSTOM_ROLE_DESCRIPTION_MAX_BYTES,
        },
        GcpBindingResourceKind, GcpBindingTargetScope, GcpRuntimePermissionsGenerator,
    },
    get_permission_set, list_permission_set_ids, BindingTarget,
};
use common::*;
use insta::assert_json_snapshot;
use rstest::rstest;

#[rstest]
#[case::stack_binding(BindingTarget::Stack, GcpBindingTargetScope::Project)]
#[case::resource_binding(BindingTarget::Resource, GcpBindingTargetScope::CurrentResource)]
fn gcp_storage_data_read_uses_stack_scoped_custom_role(
    #[case] binding_target: BindingTarget,
    #[case] expected_target: GcpBindingTargetScope,
) {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = create_gcp_storage_data_read_permission_set();
    let context = create_test_context();

    let result = generator
        .generate_bindings(&permission_set, binding_target, &context)
        .expect("should generate GCP IAM bindings successfully");

    assert_eq!(result.bindings.len(), 1);
    assert!(result.bindings[0]
        .role
        .starts_with("projects/my-project/roles/role_my_stack_storage_data_read"));
    assert_eq!(result.bindings[0].target, expected_target);
}

#[test]
fn remote_storage_data_write_is_bucket_scoped_without_sign_blob() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set =
        get_permission_set("storage/remote-data-write").expect("permission set exists");
    let context = create_test_context();

    let grant_plan = generator
        .generate_grant_plan(permission_set, BindingTarget::Resource, &context)
        .expect("remote Storage grant plan should generate");
    let resource_bindings = grant_plan.bindings_for_target(GcpBindingTargetScope::CurrentResource);

    assert!(grant_plan
        .bindings_for_target(GcpBindingTargetScope::Project)
        .is_empty());
    assert_eq!(resource_bindings.len(), 1);
    let remote_role = grant_plan
        .custom_roles_for_bindings(&resource_bindings)
        .into_iter()
        .next()
        .expect("remote Storage should use one exact custom role");
    assert_eq!(
        remote_role.included_permissions,
        vec![
            "storage.objects.create",
            "storage.objects.delete",
            "storage.objects.get",
            "storage.objects.list",
        ]
    );
}

#[test]
fn gcp_custom_role_metadata_uses_application_name_and_permission_description() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = get_permission_set("storage/data-write").expect("permission set exists");
    let context = create_test_context();

    let roles = generator
        .generate_custom_roles(permission_set, &context)
        .expect("should generate storage data-write roles");

    let storage_role = roles
        .iter()
        .find(|role| role.role_id == "role_my_stack_storage_data_write")
        .expect("storage helper role exists");
    assert_eq!(storage_role.title, "Payment Processor: Storage data write");
    assert_eq!(
        storage_role.description,
        "Used by Payment Processor. Allows reading and writing data to storage buckets and containers. Resource prefix: my-stack."
    );
}

/// The longest deployment name and resource prefix a generated setup accepts.
fn longest_names_context() -> alien_permissions::PermissionContext {
    create_test_context()
        .with_deployment_name("n".repeat(100))
        .with_stack_prefix("p".repeat(40))
}

#[test]
fn every_gcp_custom_role_description_fits_google_cloud_for_the_longest_names() {
    let context = longest_names_context();
    let prefix = context.stack_prefix.clone().expect("prefix set");
    assert_eq!(prefix.len(), 40);
    let generator = GcpRuntimePermissionsGenerator::new();
    let mut roles = 0;
    for id in list_permission_set_ids() {
        let set = get_permission_set(id).expect("listed set");
        if set.platforms.gcp.is_none() {
            continue;
        }
        for target in [BindingTarget::Stack, BindingTarget::Resource] {
            let plan = generator
                .generate_grant_plan(set, target, &context)
                .unwrap_or_else(|e| panic!("{id} {target:?}: {e}"));
            for role in &plan.custom_roles {
                roles += 1;
                assert!(
                    role.description.len() <= GCP_CUSTOM_ROLE_DESCRIPTION_MAX_BYTES,
                    "{id}: {} bytes: {}",
                    role.description.len(),
                    role.description
                );
                assert!(
                    custom_role_description_names_prefix(&role.description, &prefix),
                    "{id}: {}",
                    role.description
                );
            }
        }
    }
    // Guards against the loop above rendering no roles: every set has at least one role
    // per target.
    assert!(roles > 100, "only {roles} roles rendered");
}

#[test]
fn a_gcp_custom_role_description_that_fits_keeps_the_deployment_name() {
    let roles = GcpRuntimePermissionsGenerator::new()
        .generate_custom_roles(
            get_permission_set("sandbox/private-endpoint").expect("permission set exists"),
            &create_test_context(),
        )
        .expect("roles");
    assert_eq!(
        roles[0].description,
        "Used by Payment Processor. Project-wide: list engines; get, list network attachments; create, get, list, delete sandboxes (no execute); use networks, subnets; get operations; create Service Directory namespaces and services, delete services. Resource prefix: my-stack."
    );
}

#[test]
fn a_gcp_custom_role_description_past_the_limit_drops_the_deployment_name() {
    let roles = GcpRuntimePermissionsGenerator::new()
        .generate_custom_roles(
            get_permission_set("sandbox/private-endpoint").expect("permission set exists"),
            &longest_names_context(),
        )
        .expect("roles");
    assert_eq!(
        roles[0].description,
        format!(
            "Project-wide: list engines; get, list network attachments; create, get, list, delete sandboxes (no execute); use networks, subnets; get operations; create Service Directory namespaces and services, delete services. Resource prefix: {}.",
            "p".repeat(40)
        )
    );
}

#[test]
fn a_gcp_custom_role_description_still_past_the_limit_is_cut_and_keeps_its_ending() {
    let mut set = create_gcp_storage_data_read_permission_set();
    set.description = "é".repeat(200);
    let context = longest_names_context().with_stack_prefix("p".repeat(39));
    let roles = GcpRuntimePermissionsGenerator::new()
        .generate_custom_roles(&set, &context)
        .expect("roles");
    let ending = format!(". Resource prefix: {}.", "p".repeat(39));
    // 241 bytes are left for the description, which ends inside a two-byte character,
    // so the cut keeps 120 whole characters.
    assert_eq!(roles[0].description, format!("{}{ending}", "é".repeat(120)));
}

#[test]
fn gcp_observe_generates_project_scoped_read_grant_plan() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = get_permission_set("observe/observe").expect("permission set exists");
    let context = create_test_context();

    let result = generator
        .generate_grant_plan(permission_set, BindingTarget::Stack, &context)
        .expect("should generate GCP observe grant plan");

    assert_json_snapshot!("gcp_observe_project_scoped_read_grant_plan", result);
}

#[test]
fn gcp_permission_set_can_compile_explicit_command_permissions() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set =
        get_permission_set("worker/dispatch-command").expect("permission set exists");
    let context = create_test_context();

    let roles = generator
        .generate_custom_roles(permission_set, &context)
        .expect("should generate worker command dispatch plan");
    assert!(roles.is_empty());

    let result = generator
        .generate_bindings(permission_set, BindingTarget::Resource, &context)
        .expect("should generate queue writer bindings");

    assert_eq!(result.bindings.len(), 1);
    assert_eq!(result.bindings[0].role, "roles/pubsub.publisher");
    assert!(result
        .bindings
        .iter()
        .all(|binding| binding.target == GcpBindingTargetScope::CurrentResource));
}

#[test]
fn gcp_compute_cluster_execute_keeps_distinct_generated_role_permissions() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set =
        get_permission_set("compute-cluster/execute").expect("permission set exists");
    let context = create_test_context();

    let grant_plan = generator
        .generate_grant_plan(permission_set, BindingTarget::Stack, &context)
        .expect("should generate compute cluster execute grant plan");
    let project_bindings = grant_plan.bindings_for_target(GcpBindingTargetScope::Project);
    let project_roles = grant_plan.custom_roles_for_bindings(&project_bindings);

    assert!(project_bindings
        .iter()
        .all(|binding| binding.role != "roles/secretmanager.secretAccessor"));
    assert!(project_roles.iter().all(|role| !role
        .included_permissions
        .iter()
        .any(|permission| permission == "secretmanager.versions.access")));

    assert!(
        project_roles.iter().any(|role| {
            role.included_permissions.iter().any(|permission| {
                permission == "compute.networkEndpointGroups.attachNetworkEndpoints"
            })
        }),
        "compute-cluster/execute must include NEG endpoint registration"
    );
    assert!(
        project_roles.iter().any(|role| role
            .included_permissions
            .iter()
            .any(|permission| permission == "compute.instances.attachDisk")),
        "compute-cluster/execute must include disk attach permissions"
    );
    for left in 0..project_roles.len() {
        for right in (left + 1)..project_roles.len() {
            assert_ne!(
                project_roles[left].role_id, project_roles[right].role_id,
                "generated custom role IDs must not collide"
            );
        }
    }
}

#[rstest]
#[case::stack_binding(BindingTarget::Stack, GcpBindingTargetScope::Project)]
#[case::resource_binding(BindingTarget::Resource, GcpBindingTargetScope::CurrentResource)]
fn gcp_storage_heartbeat_custom_role_omits_object_permissions(
    #[case] binding_target: BindingTarget,
    #[case] expected_target: GcpBindingTargetScope,
) {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = get_permission_set("storage/heartbeat").expect("permission set exists");
    let context = create_test_context();

    let result = generator
        .generate_bindings(permission_set, binding_target, &context)
        .expect("should generate safe storage heartbeat binding");

    let role = generator
        .generate_custom_role(permission_set, &context)
        .expect("should generate storage heartbeat role");
    assert!(!role
        .included_permissions
        .iter()
        .any(|permission| permission.starts_with("storage.objects.")));
    assert_eq!(result.bindings.len(), 1);
    assert_eq!(result.bindings[0].target, expected_target);
}

#[test]
fn gcp_storage_management_uses_exact_custom_role_permissions() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = get_permission_set("storage/management").expect("permission set exists");
    let context = create_test_context();

    let result = generator
        .generate_bindings(permission_set, BindingTarget::Resource, &context)
        .expect("should generate conditioned storage management binding");

    assert_eq!(result.bindings.len(), 1);
    let binding = &result.bindings[0];
    assert!(binding
        .role
        .starts_with("projects/my-project/roles/role_my_stack_storage_management"));
    assert_eq!(binding.target, GcpBindingTargetScope::CurrentResource);
    let role = generator
        .generate_custom_role(permission_set, &context)
        .expect("should generate storage management role");
    assert!(!role
        .included_permissions
        .iter()
        .any(|permission| permission.starts_with("storage.objects.")));
}

#[test]
fn gcp_multi_entry_permission_sets_keep_project_and_resource_roles_separate() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set =
        get_permission_set("artifact-registry/pull").expect("permission set exists");
    let context = create_test_context().with_resource_name("app-images");

    let roles = generator
        .generate_custom_roles(permission_set, &context)
        .expect("should generate split custom roles");
    let bindings = generator
        .generate_bindings(permission_set, BindingTarget::Stack, &context)
        .expect("should generate split bindings");

    let project_binding = bindings
        .bindings
        .iter()
        .find(|binding| {
            binding.target == GcpBindingTargetScope::Project
                && roles
                    .iter()
                    .find(|role| role.name == binding.role)
                    .is_some_and(|role| {
                        role.included_permissions
                            == vec![
                                "iam.serviceAccounts.actAs",
                                "iam.serviceAccounts.getAccessToken",
                            ]
                    })
        })
        .expect("project-scoped helper binding");
    let project_role = roles
        .iter()
        .find(|role| role.name == project_binding.role)
        .expect("project role exists");

    assert_eq!(
        project_role.included_permissions,
        vec![
            "iam.serviceAccounts.actAs",
            "iam.serviceAccounts.getAccessToken"
        ]
    );
    assert!(!project_role
        .included_permissions
        .iter()
        .any(|permission| permission.starts_with("artifactregistry.")));
}

#[test]
fn gcp_queue_data_write_resource_bindings_split_topic_and_subscription() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = get_permission_set("queue/data-write").expect("permission set exists");
    let context = create_test_context().with_resource_name("jobs");

    let result = generator
        .generate_bindings(permission_set, BindingTarget::Resource, &context)
        .expect("should generate split queue bindings");

    assert_eq!(result.bindings.len(), 3);
    let topic_roles: Vec<_> = result
        .bindings
        .iter()
        .filter(|binding| binding.resource_kind == Some(GcpBindingResourceKind::PubsubTopic))
        .map(|binding| binding.role.as_str())
        .collect();
    let subscription_roles: Vec<_> = result
        .bindings
        .iter()
        .filter(|binding| binding.resource_kind == Some(GcpBindingResourceKind::PubsubSubscription))
        .map(|binding| binding.role.as_str())
        .collect();

    assert_eq!(topic_roles, vec!["roles/pubsub.publisher"]);
    assert_eq!(
        subscription_roles,
        vec!["roles/pubsub.subscriber", "roles/pubsub.viewer"]
    );
    assert!(result
        .bindings
        .iter()
        .all(|binding| binding.target == GcpBindingTargetScope::CurrentResource));
}

#[test]
fn gcp_artifact_registry_pull_resource_binding_omits_project_helper_binding() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set =
        get_permission_set("artifact-registry/pull").expect("permission set exists");
    let context = create_test_context().with_resource_name("app-images");

    let result = generator
        .generate_bindings(permission_set, BindingTarget::Resource, &context)
        .expect("should generate repository-only resource binding");

    assert_eq!(result.bindings.len(), 1);
    assert_eq!(
        result.bindings[0].resource_kind,
        Some(GcpBindingResourceKind::ArtifactRegistryRepository)
    );
    assert_eq!(
        result.bindings[0].target,
        GcpBindingTargetScope::CurrentResource
    );
}

#[test]
fn gcp_artifact_registry_management_stack_binding_is_project_scoped() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set =
        get_permission_set("artifact-registry/management").expect("permission set exists");
    let context = create_test_context();

    let result = generator
        .generate_bindings(permission_set, BindingTarget::Stack, &context)
        .expect("should generate project-scoped stack binding");

    assert_eq!(result.bindings.len(), 1);
    assert_eq!(result.bindings[0].target, GcpBindingTargetScope::Project);
}

#[test]
fn gcp_generated_custom_role_ids_fit_gcp_role_id_limits() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let context = create_test_context().with_stack_prefix("e2e-32-gcpcr-t1");

    for permission_set_id in list_permission_set_ids() {
        let permission_set = get_permission_set(permission_set_id).expect("permission set exists");
        if permission_set.platforms.gcp.is_none() {
            continue;
        }

        let roles = generator
            .generate_custom_roles(permission_set, &context)
            .expect("GCP custom roles should compile");

        for role in roles {
            assert!(
                role.role_id.len() <= 64,
                "permission set '{}' generated overlong GCP role id '{}'",
                permission_set_id,
                role.role_id
            );
            assert!(
                role.role_id
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'),
                "permission set '{}' generated invalid GCP role id '{}'",
                permission_set_id,
                role.role_id
            );
        }
    }
}

#[rstest]
#[case::data_read("storage/data-read")]
#[case::data_write("storage/data-write")]
fn gcp_storage_resource_grant_plan_isolates_service_account_signing(
    #[case] permission_set_id: &str,
) {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = get_permission_set(permission_set_id).expect("permission set exists");
    let context = create_test_context().with_resource_name("app-bucket");

    let grant_plan = generator
        .generate_grant_plan(permission_set, BindingTarget::Resource, &context)
        .expect("should generate storage grant plan");

    let resource_bindings = grant_plan.bindings_for_target(GcpBindingTargetScope::CurrentResource);
    assert!(grant_plan
        .bindings_for_target(GcpBindingTargetScope::Project)
        .is_empty());
    let account_bindings = grant_plan.bindings_for_target(GcpBindingTargetScope::ServiceAccount);

    assert_eq!(account_bindings.len(), 1);
    if permission_set_id == "storage/data-write" {
        assert_eq!(resource_bindings.len(), 2);
        assert!(resource_bindings
            .iter()
            .any(|binding| binding.role == "roles/storage.objectAdmin"));
        assert!(resource_bindings
            .iter()
            .any(|binding| binding.role == "roles/storage.bucketViewer"));
        assert!(grant_plan
            .custom_roles_for_bindings(&resource_bindings)
            .is_empty());
    } else {
        assert_eq!(resource_bindings.len(), 1);

        let resource_roles = grant_plan.custom_roles_for_bindings(&resource_bindings);
        assert_eq!(resource_roles.len(), 1);
        assert_eq!(
            resource_roles[0].included_permissions,
            [
                "storage.buckets.get",
                "storage.buckets.list",
                "storage.multipartUploads.list",
                "storage.multipartUploads.listParts",
                "storage.objects.get",
                "storage.objects.getIamPolicy",
                "storage.objects.list",
            ]
        );
    }

    let account_roles = grant_plan.custom_roles_for_bindings(&account_bindings);
    assert_eq!(account_roles.len(), 1);
    assert_eq!(
        account_roles[0].included_permissions,
        vec!["iam.serviceAccounts.signBlob"]
    );
    assert!(!account_roles[0]
        .included_permissions
        .iter()
        .any(|permission| permission.starts_with("storage.objects.")));
}

#[test]
fn gcp_resource_target_project_bindings_do_not_include_sensitive_data_permissions() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let context = create_test_context().with_resource_name("current-resource");

    for permission_set_id in list_permission_set_ids() {
        let permission_set = get_permission_set(permission_set_id).expect("permission set exists");
        if permission_set.platforms.gcp.is_none() {
            continue;
        }

        let grant_plan = generator
            .generate_grant_plan(permission_set, BindingTarget::Resource, &context)
            .expect("GCP resource grant plan should compile");
        let resource_bindings =
            grant_plan.bindings_for_target(GcpBindingTargetScope::CurrentResource);
        let project_bindings = grant_plan.bindings_for_target(GcpBindingTargetScope::Project);
        let is_mixed_target = !resource_bindings.is_empty() && !project_bindings.is_empty();

        if !is_mixed_target || !is_resource_data_permission_set(permission_set_id) {
            continue;
        }

        let project_roles = grant_plan.custom_roles_for_bindings(&project_bindings);
        for role in project_roles {
            assert!(
                !role
                    .included_permissions
                    .iter()
                    .any(|permission| is_sensitive_resource_data_permission(permission)),
                "permission set '{}' project-scoped role '{}' included sensitive data permissions: {:?}",
                permission_set_id,
                role.role_id,
                role.included_permissions
            );
        }
    }
}

#[test]
fn gcp_single_custom_role_helper_rejects_multi_entry_sets() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = get_permission_set("storage/data-read").expect("permission set exists");
    let context = create_test_context().with_resource_name("app-bucket");

    let error = generator
        .generate_custom_role(permission_set, &context)
        .expect_err("multi-entry permission set should not collapse into one custom role");

    assert!(error
        .to_string()
        .contains("generates multiple custom roles"));
}

#[rstest]
#[case::kv_heartbeat("kv/heartbeat", "datastore.entities.")]
#[case::kv_management("kv/management", "datastore.entities.")]
#[case::vault_heartbeat("vault/heartbeat", "secretmanager.versions.access")]
#[case::vault_management("vault/management", "secretmanager.versions.access")]
fn gcp_control_plane_sets_omit_sensitive_content_permissions(
    #[case] permission_set_id: &str,
    #[case] forbidden_prefix_or_permission: &str,
) {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = get_permission_set(permission_set_id).expect("permission set exists");
    let context = create_test_context();

    let roles = generator
        .generate_custom_roles(permission_set, &context)
        .expect("should generate metadata role plan");

    assert!(!roles
        .iter()
        .flat_map(|role| role.included_permissions.iter())
        .any(|permission| permission.starts_with(forbidden_prefix_or_permission)));
}

#[test]
fn gcp_vault_data_write_resource_condition_uses_project_number_and_vault_prefix() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = get_permission_set("vault/data-write")
        .expect("vault/data-write permission set should exist");
    let context = create_test_context().with_resource_name("customer-vault");

    let result = generator
        .generate_bindings(permission_set, BindingTarget::Resource, &context)
        .expect("should generate GCP vault data-write binding successfully");

    assert_eq!(result.bindings.len(), 3);
    let create_binding = result
        .bindings
        .iter()
        .find(|binding| binding.condition.is_none())
        .expect("project-scoped create binding exists");
    assert_eq!(create_binding.target, GcpBindingTargetScope::Project);

    let conditioned_binding = result
        .bindings
        .iter()
        .find(|binding| binding.condition.is_some())
        .expect("prefix-conditioned write binding exists");
    assert_eq!(conditioned_binding.target, GcpBindingTargetScope::Project);
    let condition = conditioned_binding.condition.as_ref().unwrap();
    assert_eq!(condition.title, "ResourceVaultSecrets");
    assert_eq!(
        condition.expression,
        "(resource.type == \"secretmanager.googleapis.com/Secret\" || resource.type == \"secretmanager.googleapis.com/SecretVersion\") && resource.name.startsWith(\"projects/123456789012/secrets/customer-vault-\") && !resource.name.startsWith(\"projects/123456789012/secrets/my-stack-deployer-secrets-\")"
    );
}

#[test]
fn gcp_vault_management_resource_binding_is_project_conditioned() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set =
        get_permission_set("vault/management").expect("vault/management permission set exists");
    let context = create_test_context().with_resource_name("customer-vault");

    let result = generator
        .generate_bindings(permission_set, BindingTarget::Resource, &context)
        .expect("should generate GCP vault management binding successfully");

    assert_eq!(result.bindings.len(), 1);
    let binding = &result.bindings[0];
    assert_eq!(binding.target, GcpBindingTargetScope::Project);
    assert_eq!(binding.role, "roles/secretmanager.viewer");
    let condition = binding.condition.as_ref().unwrap();
    assert_eq!(condition.title, "ResourceVaultSecretsManagement");
    assert_eq!(
        condition.expression,
        "resource.type == \"secretmanager.googleapis.com/Secret\" && resource.name.startsWith(\"projects/123456789012/secrets/customer-vault-\")"
    );
}

#[test]
fn gcp_service_account_member_generation_is_still_available_for_runtime_callers() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = create_gcp_storage_data_read_permission_set();
    let context = create_test_context();

    let result = generator
        .generate_bindings(&permission_set, BindingTarget::Resource, &context)
        .expect("should generate GCP IAM bindings successfully");

    assert_eq!(
        result.bindings[0].members,
        vec!["serviceAccount:my-sa@my-project.iam.gserviceaccount.com"]
    );
}

#[test]
fn gcp_missing_platform_error() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = create_aws_storage_data_read_permission_set();
    let context = create_test_context();

    let result = generator.generate_bindings(&permission_set, BindingTarget::Stack, &context);

    assert!(result.is_err());
    let error = result.unwrap_err();
    assert!(error
        .to_string()
        .contains("Platform 'gcp' is not supported"));
}

#[test]
fn gcp_missing_permissions_fail_closed() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let mut permission_set = create_gcp_storage_data_read_permission_set();
    permission_set.platforms.gcp.as_mut().unwrap()[0]
        .grant
        .permissions = None;
    let context = create_test_context();

    let result = generator.generate_bindings(&permission_set, BindingTarget::Stack, &context);

    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("has no permissions"));
}

#[test]
fn gcp_permission_grant_parses_predefined_and_residual_fields() {
    let permission_set: alien_core::PermissionSet = json5::from_str(
        r#"{
            id: "queue/data-write",
            description: "Queue writer",
            platforms: {
                gcp: [{
                    binding: {
                        stack: { scope: "projects/${projectName}" },
                        resource: { scope: "projects/${projectName}/topics/${resourceName}" }
                    },
                    grant: {
                        predefinedRoles: ["roles/pubsub.publisher"],
                        residualPermissions: ["pubsub.topics.get"]
                    }
                }]
            }
        }"#,
    )
    .expect("permission set parses");

    let grant = &permission_set.platforms.gcp.unwrap()[0].grant;
    assert_eq!(
        grant.predefined_roles.as_deref(),
        Some(&["roles/pubsub.publisher".to_string()][..])
    );
    assert_eq!(
        grant.residual_permissions.as_deref(),
        Some(&["pubsub.topics.get".to_string()][..])
    );
}

#[test]
fn gcp_permission_grant_rejects_invalid_predefined_role_name() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let mut permission_set = create_gcp_storage_data_read_permission_set();
    let grant = &mut permission_set.platforms.gcp.as_mut().unwrap()[0].grant;
    grant.permissions = None;
    grant.predefined_roles = Some(vec!["pubsub.publisher".to_string()]);
    let context = create_test_context();

    let result = generator.generate_bindings(&permission_set, BindingTarget::Stack, &context);

    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("invalid predefined role"));
}

fn is_sensitive_resource_data_permission(permission: &str) -> bool {
    matches!(
        permission,
        "storage.objects.get"
            | "storage.objects.list"
            | "secretmanager.versions.access"
            | "datastore.entities.get"
            | "datastore.entities.list"
            | "pubsub.subscriptions.consume"
    )
}

fn is_resource_data_permission_set(permission_set_id: &str) -> bool {
    permission_set_id.starts_with("storage/")
        || permission_set_id.starts_with("vault/")
        || permission_set_id.starts_with("kv/")
        || permission_set_id.starts_with("queue/")
}

fn custom_role_ids(resource_prefix: &str, permission_set_id: &str) -> Vec<String> {
    let permission_set = get_permission_set(permission_set_id).expect("permission set exists");
    GcpRuntimePermissionsGenerator::new()
        .generate_custom_roles(
            permission_set,
            &create_test_context().with_stack_prefix(resource_prefix),
        )
        .expect("GCP custom roles should compile")
        .into_iter()
        .map(|role| role.role_id)
        .collect()
}

#[test]
fn gcp_custom_role_ids_differ_for_prefixes_sharing_their_first_18_characters() {
    for permission_set_id in list_permission_set_ids() {
        let permission_set = get_permission_set(permission_set_id).expect("permission set exists");
        if permission_set.platforms.gcp.is_none() {
            continue;
        }
        let eu = custom_role_ids("customer-acme-prod-eu", permission_set_id);
        let us = custom_role_ids("customer-acme-prod-us", permission_set_id);

        assert_eq!(eu.len(), us.len());
        for role_id in &eu {
            assert!(
                !us.contains(role_id),
                "'{permission_set_id}' gives both deployments the role ID '{role_id}'"
            );
        }
    }
}

/// Expected namespaces were produced by `terraform console` evaluating the
/// generated module's `gcp_custom_role_prefix` local with each `resource_prefix`.
#[rstest]
#[case::short("acme", "acme")]
#[case::hyphenated("acme-prod", "acme_prod")]
#[case::exactly_18("customer-acme-prod", "customer_acme_prod")]
#[case::nineteen("acme-platform-eu-12", "acme_plat_20cb2504")]
#[case::hyphen_at_cut("customer-acme-prod-eu", "customer__2e6bb8cf")]
#[case::forty("abcdefgh-ijklmnopqrs-tuvwxyz0123-456789", "abcdefgh__10cdde91")]
fn gcp_custom_role_namespace_matches_terraform(
    #[case] resource_prefix: &str,
    #[case] expected: &str,
) {
    assert_eq!(
        alien_permissions::generators::custom_role_namespace_for_prefix(resource_prefix),
        expected
    );
    let role_ids = custom_role_ids(resource_prefix, "storage/data-read");
    assert!(!role_ids.is_empty());
    for role_id in role_ids {
        assert!(
            role_id.starts_with(&format!("role_{expected}_")),
            "{role_id}"
        );
    }
}

#[test]
fn gcp_custom_role_namespace_override_keeps_existing_role_ids() {
    let permission_set = get_permission_set("storage/data-read").expect("permission set exists");
    let context = create_test_context()
        .with_stack_prefix("customer-acme-prod-eu")
        .with_gcp_custom_role_namespace("customer_acme_prod");

    let roles = GcpRuntimePermissionsGenerator::new()
        .generate_custom_roles(permission_set, &context)
        .expect("GCP custom roles should compile");

    // The IDs runtime setup created for this prefix before long prefixes were hashed.
    assert_eq!(
        roles
            .iter()
            .map(|role| role.name.as_str())
            .collect::<Vec<_>>(),
        vec![
            "projects/my-project/roles/role_customer_acme_prod_read_cloud_storage_objects",
            "projects/my-project/roles/role_customer_acme_prod_sign_cloud_storage_download_urls",
        ]
    );
    assert_eq!(
        alien_permissions::generators::legacy_custom_role_namespace_for_prefix(
            "customer-acme-prod-eu"
        ),
        "customer_acme_prod"
    );
}

#[test]
fn gcp_custom_role_description_names_only_its_exact_prefix() {
    use alien_permissions::generators::custom_role_description_names_prefix as names;

    let description = "Used by Acme. Allows reading data. Resource prefix: acme-prod.";
    assert!(names(description, "acme-prod"));
    assert!(!names(description, "acme"));
    assert!(!names(description, "prod"));
    assert!(!names("Allows reading data. Resource prefix: acme.", "cme"));
    assert!(!names(
        "Allows reading data. Resource prefix: acme.extra.",
        "acme"
    ));
}

#[test]
fn storage_signing_targets_only_the_executing_account_for_both_grant_scopes() {
    let generator = GcpRuntimePermissionsGenerator::new();
    for set_id in ["storage/data-read", "storage/data-write"] {
        let set = get_permission_set(set_id).unwrap();
        for scope in [BindingTarget::Stack, BindingTarget::Resource] {
            let mut targets = Vec::new();
            for account in ["reader", "writer"] {
                let context = alien_permissions::PermissionContext::new()
                    .with_project_name("example-project")
                    .with_stack_prefix("example")
                    .with_resource_name("objects")
                    .with_service_account_name(account);
                let plan = generator.generate_grant_plan(set, scope, &context).unwrap();
                let bindings = plan.bindings_for_target(GcpBindingTargetScope::ServiceAccount);
                assert_eq!(bindings.len(), 1);
                let binding = &bindings[0];
                assert_eq!(binding.target_resource_name.as_deref(), Some(format!("projects/example-project/serviceAccounts/{account}@example-project.iam.gserviceaccount.com").as_str()));
                assert_eq!(
                    binding.members,
                    [format!(
                        "serviceAccount:{account}@example-project.iam.gserviceaccount.com"
                    )]
                );
                assert!(binding.condition.is_none());
                let roles = plan.custom_roles_for_bindings(&bindings);
                assert_eq!(roles.len(), 1);
                assert_eq!(
                    roles[0].included_permissions,
                    ["iam.serviceAccounts.signBlob"]
                );
                for binding in plan.bindings_for_target(GcpBindingTargetScope::Project) {
                    assert_ne!(binding.role, roles[0].name);
                    assert!(binding.target_resource_name.is_none());
                }
                targets.push(binding.target_resource_name.clone());
            }
            assert_ne!(targets[0], targets[1]);
        }
    }
}

#[test]
fn storage_signing_refuses_missing_or_unresolved_executing_identity() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let set = get_permission_set("storage/data-read").unwrap();
    for account in [
        None,
        Some(""),
        Some(" "),
        Some("${serviceAccountName}"),
        Some("SERVICE_ACCOUNT"),
    ] {
        let mut context =
            alien_permissions::PermissionContext::new().with_project_name("example-project");
        context.service_account_name = account.map(str::to_owned);
        for scope in [BindingTarget::Stack, BindingTarget::Resource] {
            assert!(generator.generate_grant_plan(set, scope, &context).is_err());
        }
    }
}

#[rstest]
#[case::provision("service-account/provision")]
#[case::management("service-account/management")]
#[case::heartbeat("service-account/heartbeat")]
fn service_account_quota_inventory_is_project_scoped(
    #[case] permission_set_id: &str,
    #[values(BindingTarget::Stack, BindingTarget::Resource)] binding_target: BindingTarget,
) {
    let generator = GcpRuntimePermissionsGenerator::new();
    let permission_set = get_permission_set(permission_set_id).expect("permission set exists");
    let context = create_test_context();
    let plan = generator
        .generate_grant_plan(permission_set, binding_target, &context)
        .expect("service-account grant plan should generate");
    let bindings = plan.bindings_for_target(GcpBindingTargetScope::Project);
    let roles = plan.custom_roles_for_bindings(&bindings);
    let inventory_roles: Vec<_> = roles
        .into_iter()
        .filter(|role| {
            role.included_permissions
                .iter()
                .any(|p| p == "iam.serviceAccounts.list")
        })
        .collect();
    assert_eq!(inventory_roles.len(), 1);
    let inventory_binding = bindings
        .iter()
        .find(|binding| binding.role == inventory_roles[0].name)
        .expect("inventory role must be bound at project scope");
    assert!(inventory_binding.condition.is_none());
    assert!(!inventory_roles[0]
        .included_permissions
        .iter()
        .any(|p| p.contains("getAccessToken") || p.contains("keys")));
}

#[test]
fn a_set_that_declares_no_gcp_entries_grants_nothing_on_gcp() {
    let generator = GcpRuntimePermissionsGenerator::new();
    let context = create_test_context();
    let permission_set = get_permission_set("redis/management").expect("permission set exists");

    let roles = generator
        .generate_custom_roles(permission_set, &context)
        .expect("an explicitly empty GCP list is valid");
    assert!(roles.is_empty());

    let plan = generator
        .generate_grant_plan(permission_set, BindingTarget::Stack, &context)
        .expect("an explicitly empty GCP list is valid");
    assert!(plan.bindings.is_empty());
    assert!(plan.custom_roles.is_empty());
}
