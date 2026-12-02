//! EKS CloudFormation target coverage.

use super::helpers::{
    custom_resource_registration, render_built_ins_target, render_built_ins_template,
};
use alien_cloudformation::{CloudFormationTarget, RegistrationMode};
use alien_core::{
    CapacityGroup, ComputeCluster, ComputePoolSelection, ComputeSettings,
    KubernetesCertificateMode, KubernetesCluster, KubernetesClusterOwnership,
    KubernetesClusterProvider, KubernetesExposureSettings, KubernetesHeartbeatMode,
    KubernetesIngressRouteProfile, KubernetesRouteProfile, KubernetesRouteProviderOptions,
    KubernetesSettings, PermissionProfile, RemoteStackManagement, ResourceLifecycle,
    ServiceAccount, Stack, StackSettings, Storage,
};

#[test]
fn eks_compute_pools_do_not_emit_cloud_fleets_or_choices() {
    let baseline = Stack::new("portable".to_string())
        .add(
            Storage::new("data".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .build();
    let stack = Stack::new("portable".to_string())
        .add(
            Storage::new("data".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            ComputeCluster::new("compute".to_string())
                .capacity_group(CapacityGroup {
                    group_id: "apps".to_string(),
                    instance_type: None,
                    profile: None,
                    min_size: 1,
                    max_size: 3,
                    scale_policy: None,
                    nested_virtualization: None,
                    data_disk_gib_range: None,
                })
                .dynamic_container_pool("apps".to_string())
                .build(),
            ResourceLifecycle::Frozen,
        )
        .build();
    let settings = StackSettings {
        compute: Some(ComputeSettings {
            containers: Default::default(),
            pools: [(
                "apps".to_string(),
                ComputePoolSelection::Fixed {
                    machines: 2,
                    machine: Some("provider-machine".to_string()),
                    failure_domains: None,
                    data_disk_gib: None,
                },
            )]
            .into_iter()
            .collect(),
        }),
        ..Default::default()
    };
    let render = |stack: &Stack, settings| {
        render_built_ins_template(
            stack,
            settings,
            RegistrationMode::OutputsFallback,
            CloudFormationTarget::Eks,
            "kubernetes",
            "portable compute pools",
        )
        .0
    };
    // Full template equality proves the pool adds neither fleet infrastructure,
    // machine-choice parameters nor cloud registration entries. Both templates
    // also pass the normal CloudFormation linter in the render helper.
    assert_eq!(
        serde_json::to_value(render(&stack, settings)).unwrap(),
        serde_json::to_value(render(&baseline, StackSettings::default())).unwrap(),
    );
}

#[test]
fn eks_target_renders_managed_cluster_and_kubernetes_import_payload() {
    let stack = Stack::new("kubernetes".to_string())
        .add(
            KubernetesCluster::new("kubernetes".to_string())
                .provider(KubernetesClusterProvider::Eks)
                .ownership(KubernetesClusterOwnership::Managed)
                .namespace("alien".to_string())
                .heartbeat_mode(KubernetesHeartbeatMode::KubernetesApiAndCloudMetadata)
                .build(),
            ResourceLifecycle::Frozen,
        )
        .build();

    let yaml = render_built_ins_target(
        &stack,
        StackSettings::default(),
        RegistrationMode::OutputsFallback,
        CloudFormationTarget::Eks,
        "kubernetes",
        "eks managed cluster",
    );

    assert!(yaml.contains("Type: AWS::EKS::Cluster"));
    assert!(yaml.contains("Type: AWS::IAM::OIDCProvider"));
    assert!(yaml.contains("DeploymentPlatform:"));
    assert!(yaml.contains("Value: kubernetes"));
    assert!(yaml.contains("DeploymentBasePlatform:"));
    assert!(yaml.contains("Value: aws"));
    assert!(!yaml.contains("DeploymentHelmValues:"));
    assert!(yaml.contains("KubernetesClusterRole:"));
    let cluster_role = yaml
        .split("KubernetesClusterRole:")
        .nth(1)
        .expect("template should include EKS cluster role")
        .split("KubernetesNodeRole:")
        .next()
        .expect("cluster role should precede node role");
    assert!(cluster_role.contains("sts:AssumeRole"));
    assert!(cluster_role.contains("sts:TagSession"));
    let node_role = yaml
        .split("KubernetesNodeRole:")
        .nth(1)
        .expect("template should include EKS node role")
        .split("Kubernetes:")
        .next()
        .expect("node role should precede cluster");
    assert!(node_role.contains("sts:AssumeRole"));
    assert!(!node_role.contains("sts:TagSession"));
    assert!(!yaml.contains("Type: AWS::EKS::Nodegroup"));
    assert!(!yaml.contains("KubernetesManagedNodeRole:"));
    assert!(!yaml.contains("t4g.medium"));
    assert!(!yaml.contains("managedAcmImport"));
    assert!(yaml.contains("NodePools:"));
    assert!(yaml.contains("- system"));
    assert!(yaml.contains("- general-purpose"));
}

#[test]
fn eks_target_remote_management_uses_management_role_trust() {
    let stack = Stack::new("kubernetes".to_string())
        .add(
            KubernetesCluster::new("kubernetes".to_string())
                .provider(KubernetesClusterProvider::Eks)
                .ownership(KubernetesClusterOwnership::Managed)
                .namespace("alien".to_string())
                .heartbeat_mode(KubernetesHeartbeatMode::KubernetesApiAndCloudMetadata)
                .build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            RemoteStackManagement::new("management".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .build();
    let yaml = render_built_ins_target(
        &stack,
        StackSettings::default(),
        RegistrationMode::OutputsFallback,
        CloudFormationTarget::Eks,
        "kubernetes",
        "eks remote management",
    );

    assert!(yaml.contains("DeploymentManagementConfig:"));
    assert!(yaml.contains("Value: 'null'") || yaml.contains("Value: null"));
    assert!(yaml.contains("ManagementRole:"));
    assert!(yaml.contains("sts:AssumeRole"));
    assert!(yaml.contains("AllowManagingRole"));
    assert!(yaml.contains("sts:AssumeRoleWithWebIdentity"));
    assert!(yaml.contains("sts.amazonaws.com"));
    assert!(yaml.contains("system:serviceaccount:alien:${AWS::StackName}-manager-sa"));
}

#[test]
fn eks_target_irsa_references_generated_cluster_resource() {
    let stack = Stack::new("kubernetes".to_string())
        .permission(
            "execution",
            PermissionProfile::new().global(["storage/data-read"]),
        )
        .add(
            KubernetesCluster::new("kubernetes".to_string())
                .provider(KubernetesClusterProvider::Eks)
                .ownership(KubernetesClusterOwnership::Managed)
                .namespace("alien".to_string())
                .heartbeat_mode(KubernetesHeartbeatMode::KubernetesApiAndCloudMetadata)
                .build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            ServiceAccount::new("execution-sa".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            RemoteStackManagement::new("management".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .build();

    let yaml = render_built_ins_target(
        &stack,
        StackSettings::default(),
        RegistrationMode::OutputsFallback,
        CloudFormationTarget::Eks,
        "kubernetes",
        "eks managed cluster with irsa",
    );

    assert!(yaml.contains("- KubernetesCluster"));
    assert!(!yaml.contains("- Kubernetes\n"));
    assert!(yaml.contains("KubernetesOidcProvider:"));
    assert!(yaml.contains("OpenIdConnectIssuerUrl"));
    assert!(!yaml.contains("EbsCsiAddon"));
    assert!(!yaml.contains("aws-ebs-csi-driver"));
}

#[test]
fn eks_target_preserves_configured_kubernetes_exposure() {
    let stack = Stack::new("kubernetes".to_string())
        .add(
            KubernetesCluster::new("kubernetes".to_string())
                .provider(KubernetesClusterProvider::Eks)
                .ownership(KubernetesClusterOwnership::Managed)
                .namespace("alien".to_string())
                .heartbeat_mode(KubernetesHeartbeatMode::KubernetesApiAndCloudMetadata)
                .build(),
            ResourceLifecycle::Frozen,
        )
        .build();
    let mut settings = StackSettings::default();
    settings.kubernetes = Some(KubernetesSettings {
        cluster: None,
        exposure: Some(KubernetesExposureSettings::Generated {
            route: KubernetesRouteProfile::Ingress(KubernetesIngressRouteProfile {
                controller: Some("eks.amazonaws.com/alb".to_string()),
                ingress_class_name: "custom-alb".to_string(),
                provider: Some(KubernetesRouteProviderOptions::AwsAlb {
                    scheme: "internet-facing".to_string(),
                    target_type: "ip".to_string(),
                    ip_address_type: None,
                    subnet_ids: vec![],
                }),
                ..Default::default()
            }),
            certificate: KubernetesCertificateMode::None,
        }),
    });

    let yaml = render_built_ins_target(
        &stack,
        settings,
        super::helpers::custom_resource_registration(),
        CloudFormationTarget::Eks,
        "kubernetes",
        "eks managed cluster no tls exposure",
    );

    assert!(yaml.contains("namespace: alien"));
    assert!(yaml.contains("mode: generated"));
    assert!(yaml.contains("mode: none"));
    assert!(yaml.contains("ingressClassName: custom-alb"));
    assert!(!yaml.contains("managedAcmImport"));
}

#[test]
fn eks_custom_domain_requires_acm_certificate_arn() {
    let stack = Stack::new("kubernetes".to_string())
        .add(
            KubernetesCluster::new("kubernetes".to_string())
                .provider(KubernetesClusterProvider::Eks)
                .ownership(KubernetesClusterOwnership::Managed)
                .namespace("default".to_string())
                .heartbeat_mode(KubernetesHeartbeatMode::KubernetesApiAndCloudMetadata)
                .build(),
            ResourceLifecycle::Frozen,
        )
        .build();

    let yaml = render_built_ins_target(
        &stack,
        StackSettings::default(),
        RegistrationMode::OutputsFallback,
        CloudFormationTarget::Eks,
        "kubernetes",
        "eks custom domain certificate validation",
    );
    let template: serde_json::Value =
        serde_yaml::from_str(&yaml).expect("template YAML should parse");

    let pattern = regex::Regex::new(
        template["Parameters"]["CertificateArn"]["AllowedPattern"]
            .as_str()
            .expect("CertificateArn has an AllowedPattern"),
    )
    .expect("CertificateArn pattern compiles");
    for accepted in [
        "",
        "arn:aws:acm:us-east-1:123456789012:certificate/0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0",
        "arn:aws-us-gov:acm:us-gov-west-1:123456789012:certificate/0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0",
    ] {
        assert!(pattern.is_match(accepted), "must accept {accepted:?}");
    }
    for rejected in [
        "arn:aws:iam::123456789012:role/not-a-certificate",
        "arn:aws:acm:us-east-1:123456789012:certificate/a\"b",
    ] {
        assert!(!pattern.is_match(rejected), "must reject {rejected:?}");
    }

    let rule = &template["Rules"]["CustomDomainCertificate"]["Assertions"][0];
    assert_eq!(
        rule["AssertDescription"],
        serde_json::Value::String(
            "CertificateArn must be set to an AWS ACM certificate ARN when DomainName is set."
                .to_string()
        )
    );
    assert!(
        rule["Assert"]["Fn::Or"].is_array(),
        "custom-domain certificate rule should be a CloudFormation Fn::Or assertion"
    );
}

#[test]
fn eks_target_attaches_storage_permissions_to_irsa_service_account() {
    let stack = Stack::new("kubernetes".to_string())
        .permission(
            "app",
            PermissionProfile::new().resource("files", ["storage/data-write"]),
        )
        .add(
            KubernetesCluster::new("kubernetes".to_string())
                .provider(KubernetesClusterProvider::Eks)
                .ownership(KubernetesClusterOwnership::Managed)
                .namespace("alien".to_string())
                .heartbeat_mode(KubernetesHeartbeatMode::KubernetesApiAndCloudMetadata)
                .build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            Storage::new("files".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            ServiceAccount::new("app-sa".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .build();

    let yaml = render_built_ins_target(
        &stack,
        StackSettings::default(),
        RegistrationMode::OutputsFallback,
        CloudFormationTarget::Eks,
        "kubernetes",
        "eks storage permissions",
    );

    assert!(yaml.contains("Type: AWS::IAM::Policy"));
    assert!(yaml.contains("- Ref: AppSaRole"));
    assert!(yaml.contains("s3:PutObject"));
    assert!(yaml.contains("arn:${AWS::Partition}:s3:::${Files}/*"));
}

#[test]
fn eks_cloudformation_rejects_unsupported_network_and_identity_names() {
    let cluster = KubernetesCluster::new("kubernetes".to_string())
        .provider(KubernetesClusterProvider::Eks)
        .ownership(KubernetesClusterOwnership::Managed)
        .namespace("alien".to_string())
        .heartbeat_mode(KubernetesHeartbeatMode::KubernetesApiAndCloudMetadata)
        .build();
    let stack = Stack::new("portable".to_string())
        .add(cluster.clone(), ResourceLifecycle::Frozen)
        .build();
    let error = super::helpers::try_render_built_ins(
        &stack,
        StackSettings {
            network: Some(alien_core::NetworkSettings::UseDefault),
            ..Default::default()
        },
        RegistrationMode::OutputsFallback,
        CloudFormationTarget::Eks,
        "kubernetes",
        "unsupported default discovery",
    )
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("automatic default-VPC discovery is not supported"));

    for profile in [
        "Uppercase",
        "punctuation_name",
        "abcdefghijklmnopqrstuvwxyz",
    ] {
        let stack = Stack::new("portable".to_string())
            .add(cluster.clone(), ResourceLifecycle::Frozen)
            .add(
                ServiceAccount::new(format!("{profile}-sa")).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let error = super::helpers::try_render_built_ins(
            &stack,
            StackSettings::default(),
            RegistrationMode::OutputsFallback,
            CloudFormationTarget::Eks,
            "kubernetes",
            "unsupported identity name",
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("lowercase DNS label of at most 24 characters"));
    }
}

#[test]
fn eks_requires_two_zones_while_native_aws_retains_single_zone_networking() {
    let stack = Stack::new("single-zone".to_string())
        .add(
            alien_core::Network::new("network".to_string())
                .settings(alien_core::NetworkSettings::Create {
                    cidr: None,
                    availability_zones: 1,
                })
                .build(),
            ResourceLifecycle::Frozen,
        )
        .build();
    let error = super::helpers::try_render_built_ins(
        &stack,
        StackSettings {
            network: Some(alien_core::NetworkSettings::Create {
                cidr: None,
                availability_zones: 1,
            }),
            ..Default::default()
        },
        RegistrationMode::OutputsFallback,
        CloudFormationTarget::Eks,
        "kubernetes",
        "single-zone EKS",
    )
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("at least two distinct Availability Zones"));
    // Real lint verifies the native AWS one-zone package remains installable.
    render_built_ins_target(
        &stack,
        StackSettings {
            network: Some(alien_core::NetworkSettings::Create {
                cidr: None,
                availability_zones: 1,
            }),
            ..Default::default()
        },
        RegistrationMode::OutputsFallback,
        CloudFormationTarget::Aws,
        "aws",
        "single-zone AWS network",
    );
}

fn contains_null(value: &serde_yaml::Value) -> bool {
    match value {
        serde_yaml::Value::Null => true,
        serde_yaml::Value::Sequence(items) => items.iter().any(contains_null),
        serde_yaml::Value::Mapping(map) => map
            .iter()
            .any(|(k, v)| contains_null(k) || contains_null(v)),
        serde_yaml::Value::Tagged(tagged) => contains_null(&tagged.value),
        _ => false,
    }
}

/// CloudFormation rejects `null` anywhere in a template, so the Kubernetes
/// registration omits `ManagementConfig` instead of setting it to null.
#[test]
fn eks_registration_omits_management_config_and_template_has_no_null() {
    let stack = Stack::new("kubernetes".to_string())
        .add(
            KubernetesCluster::new("kubernetes".to_string())
                .provider(KubernetesClusterProvider::Eks)
                .ownership(KubernetesClusterOwnership::Managed)
                .namespace("alien".to_string())
                .heartbeat_mode(KubernetesHeartbeatMode::KubernetesApiAndCloudMetadata)
                .build(),
            ResourceLifecycle::Frozen,
        )
        .build();

    for registration in [
        custom_resource_registration(),
        RegistrationMode::OutputsFallback,
    ] {
        let yaml = render_built_ins_target(
            &stack,
            StackSettings::default(),
            registration,
            CloudFormationTarget::Eks,
            "kubernetes",
            "eks no null",
        );
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).expect("valid YAML");
        assert!(
            !contains_null(&parsed),
            "rendered template contains a null value:\n{yaml}"
        );
    }

    let yaml = render_built_ins_target(
        &stack,
        StackSettings::default(),
        custom_resource_registration(),
        CloudFormationTarget::Eks,
        "kubernetes",
        "eks registration",
    );
    let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
    let props = &parsed["Resources"]["DeploymentRegistration"]["Properties"];
    assert!(props.is_mapping(), "registration resource missing:\n{yaml}");
    assert!(props.get("ManagementConfig").is_none());
    assert!(props.get("StackSettings").is_some());
    assert_eq!(
        props["StackSettings"]["deploymentModel"].as_str(),
        Some("pull"),
        "an EKS stack registers as a pull deployment:\n{yaml}"
    );
    // Cloud stacks stay push.
    let aws = render_built_ins_target(
        &Stack::new("aws".to_string()).build(),
        StackSettings::default(),
        custom_resource_registration(),
        CloudFormationTarget::Aws,
        "aws",
        "aws registration",
    );
    let aws: serde_yaml::Value = serde_yaml::from_str(&aws).unwrap();
    assert_eq!(
        aws["Resources"]["DeploymentRegistration"]["Properties"]["StackSettings"]
            ["deploymentModel"]
            .as_str(),
        Some("push")
    );
}
