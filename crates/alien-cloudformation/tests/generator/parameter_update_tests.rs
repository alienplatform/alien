//! Parameter-only stack updates.
//!
//! Customers scale and reconfigure an installed stack by changing a parameter on
//! the existing template (`--use-previous-template`, or "Use existing template"
//! in the console). That only works when the stored template still references
//! the parameter. The `AWS::LanguageExtensions` transform resolves every
//! parameter to a literal when it processes a template, and CloudFormation
//! reuses that processed copy, so such an update reported "no changes".
//!
//! To check a rendered template against AWS: create a stack from it, run
//! `aws cloudformation update-stack --use-previous-template` changing only
//! `ComputeStatefulMachines`, and confirm the change set modifies the
//! registration's `StackSettings`.

use alien_cloudformation::{
    generate_cloudformation_template, to_yaml, CfEmitter, CfExpression, CfRegistry, CfResource,
    CloudFormationOptions, CloudFormationTarget, RegistrationMode,
};
use alien_core::{
    import::EmitContext, CapacityGroup, CapacityGroupScalePolicy, ComputeChoiceRange,
    ComputeCluster, ComputePoolSelection, ComputeSettings, Network, NetworkSettings, Platform,
    ResourceLifecycle, Result, Stack, StackSettings, Storage, Worker, WorkerCode,
};
use serde_json::{json, Value};

/// Stands in for the platform's compute-cluster emitter, which this crate does
/// not ship. The parameters under test come from the generator, not the emitter.
struct ComputeClusterEmitter;

impl CfEmitter for ComputeClusterEmitter {
    fn emit_resources(&self, ctx: &EmitContext<'_>) -> Result<Vec<CfResource>> {
        let logical_id = ctx.name_for(ctx.resource_id).expect("logical id");
        Ok(vec![CfResource::new(
            logical_id.to_string(),
            "AWS::CloudFormation::WaitConditionHandle".to_string(),
        )])
    }

    fn emit_import_ref(&self, ctx: &EmitContext<'_>) -> Result<CfExpression> {
        let logical_id = ctx.name_for(ctx.resource_id).expect("logical id");
        Ok(CfExpression::object([(
            "clusterId",
            CfExpression::ref_(logical_id),
        )]))
    }
}

fn range(min: u32, max: u32, default: u32) -> ComputeChoiceRange {
    ComputeChoiceRange { min, max, default }
}

fn group(group_id: &str, scale_policy: CapacityGroupScalePolicy) -> CapacityGroup {
    CapacityGroup {
        group_id: group_id.to_string(),
        instance_type: None,
        profile: None,
        min_size: 1,
        max_size: 4,
        scale_policy: Some(scale_policy),
        nested_virtualization: None,
        data_disk_gib_range: None,
    }
}

/// True when `value` reads parameter `name` through `Ref` or `Fn::Sub`.
fn references(value: &Value, name: &str) -> bool {
    match value {
        Value::Object(fields) => {
            fields.get("Ref").and_then(Value::as_str) == Some(name)
                || match fields.get("Fn::Sub") {
                    Some(Value::String(template)) => template.contains(&format!("${{{name}}}")),
                    Some(Value::Array(arguments)) => {
                        arguments.first().is_some_and(|template| {
                            template
                                .as_str()
                                .is_some_and(|template| template.contains(&format!("${{{name}}}")))
                        }) || arguments
                            .iter()
                            .skip(1)
                            .any(|value| references(value, name))
                    }
                    _ => false,
                }
                || fields.values().any(|value| references(value, name))
        }
        Value::Array(items) => items.iter().any(|value| references(value, name)),
        _ => false,
    }
}

#[test]
fn every_parameter_stays_live_for_updates_that_reuse_the_template() {
    let network = NetworkSettings::Create {
        cidr: None,
        availability_zones: 2,
    };
    let storage = Storage::new("data".to_string()).build();
    let stack = Stack::new("parameter-updates".to_string())
        .add(
            Network::new("default-network".to_string())
                .settings(network.clone())
                .build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            ComputeCluster::new("compute".to_string())
                .capacity_group(group(
                    "stateful",
                    CapacityGroupScalePolicy::Fixed {
                        machines: range(2, 4, 2),
                    },
                ))
                .capacity_group(CapacityGroup {
                    // Deployments pick a data disk size for this pool; `stateful`
                    // declares none, so it gets no parameter.
                    data_disk_gib_range: Some(range(0, 500, 100)),
                    ..group(
                        "general",
                        CapacityGroupScalePolicy::Autoscale {
                            min: range(1, 2, 1),
                            max: range(2, 4, 3),
                        },
                    )
                })
                .build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            Worker::new("api".to_string())
                .code(WorkerCode::Image {
                    image: "example.com/api:1".to_string(),
                })
                .permissions("execution".to_string())
                .link(&storage)
                .build(),
            ResourceLifecycle::Frozen,
        )
        .add(storage, ResourceLifecycle::Frozen)
        .build();
    let settings = StackSettings {
        network: Some(network),
        compute: Some(ComputeSettings {
            containers: Default::default(),
            pools: [
                (
                    "stateful".to_string(),
                    ComputePoolSelection::Fixed {
                        machines: 2,
                        machine: Some("m7g.large".to_string()),
                        failure_domains: None,
                        data_disk_gib: None,
                    },
                ),
                (
                    "general".to_string(),
                    ComputePoolSelection::Autoscale {
                        min: 1,
                        max: 3,
                        machine: Some("m7g.large".to_string()),
                        failure_domains: None,
                        data_disk_gib: Some(40),
                    },
                ),
            ]
            .into_iter()
            .collect(),
        }),
        ..StackSettings::default()
    };
    let mut registry = CfRegistry::built_in();
    registry.register(
        ComputeCluster::RESOURCE_TYPE,
        Platform::Aws,
        ComputeClusterEmitter,
    );

    for registration in [
        RegistrationMode::Both {
            lambda_arn: "arn:aws:lambda:us-east-1:123456789012:function:register".to_string(),
            callback_url: None,
        },
        RegistrationMode::OutputsFallback,
    ] {
        let template = generate_cloudformation_template(
            &stack,
            CloudFormationOptions {
                pins: alien_core::SetupPins::compiled_in(),
                registry: &registry,
                source_stack: &stack,
                target: CloudFormationTarget::Aws,
                stack_settings: settings.clone(),
                setup_target: "aws".to_string(),
                setup_fingerprint: "test".to_string(),
                setup_fingerprint_version: 1,
                registration,
                description: Some("parameter updates".to_string()),
                management_trust: Default::default(),
            },
        )
        .expect("template should render");

        assert!(
            template.transform.is_empty(),
            "a transform resolves parameters into the stored template: {:?}",
            template.transform
        );
        let rendered = serde_json::to_value(&template).expect("template serializes");
        let rendered_text = rendered.to_string();
        for function in ["Fn::ToJsonString", "Fn::Length", "Fn::ForEach"] {
            assert!(
                !rendered_text.contains(function),
                "{function} needs the transform"
            );
        }
        // `ManagingAccountId` is read only by resources that pull images from the
        // management account, and this stack has none.
        for name in template
            .parameters
            .keys()
            .filter(|name| name.as_str() != "ManagingAccountId")
        {
            assert!(
                ["Resources", "Outputs", "Conditions", "Rules"]
                    .iter()
                    .any(|section| references(&rendered[section], name)),
                "parameter '{name}' is never read, so changing it cannot update the stack"
            );
        }

        let compute = match rendered["Resources"].get("DeploymentRegistration") {
            Some(registration) => registration["Properties"]["StackSettings"]["compute"].clone(),
            None => {
                let settings = super::helpers::output_json(
                    &rendered,
                    "DeploymentStackSettings",
                    &[
                        ("NetworkModeCreate", true),
                        ("HasVpcCidr", false),
                        ("HasDomainName", false),
                    ]
                    .into_iter()
                    .collect(),
                );
                settings["compute"].clone()
            }
        };
        let live = |name: &str| match rendered["Resources"].get("DeploymentRegistration") {
            Some(_) => json!({ "Ref": name }),
            None => json!(format!("${{{name}}}")),
        };
        assert_eq!(
            compute["pools"]["stateful"]["machines"],
            live("ComputeStatefulMachines")
        );
        assert_eq!(
            compute["pools"]["stateful"]["machine"],
            live("ComputeStatefulMachine")
        );
        assert_eq!(
            compute["pools"]["general"]["min"],
            live("ComputeGeneralMin")
        );
        assert_eq!(
            compute["pools"]["general"]["max"],
            live("ComputeGeneralMax")
        );
        assert_eq!(
            compute["pools"]["general"]["machine"],
            live("ComputeGeneralMachine")
        );

        assert_eq!(
            compute["pools"]["general"]["dataDiskGib"],
            live("ComputeGeneralDataDiskGib")
        );
        assert!(compute["pools"]["stateful"].get("dataDiskGib").is_none());
        let data_disk = &rendered["Parameters"]["ComputeGeneralDataDiskGib"];
        assert_eq!(data_disk["Type"], "Number");
        // The deployment's saved pick, not the release default of 100.
        assert_eq!(data_disk["Default"], json!(40));
        assert_eq!(data_disk["MinValue"], json!(0));
        assert_eq!(data_disk["MaxValue"], json!(500));
        assert!(rendered["Parameters"]
            .get("ComputeStatefulDataDiskGib")
            .is_none());

        // The machine override lists only machines that can run the pool: the Graviton
        // pick fixes its architecture, so x86 machines are left out.
        let machines: Vec<&str> = rendered["Parameters"]["ComputeGeneralMachine"]["AllowedValues"]
            .as_array()
            .expect("the machine override lists its allowed values")
            .iter()
            .map(|value| value.as_str().expect("machine names are strings"))
            .collect();
        assert!(machines.contains(&"m7g.large"));
        assert!(machines.contains(&""));
        assert!(!machines.contains(&"m8i.large"));
        for machine in machines.iter().filter(|machine| !machine.is_empty()) {
            let spec = alien_core::instance_catalog::find_instance_type(Platform::Aws, machine)
                .unwrap_or_else(|| panic!("{machine} is not a catalog machine"));
            assert_eq!(
                spec.architecture,
                alien_core::instance_catalog::Architecture::Arm64,
                "{machine}"
            );
        }

        let yaml = to_yaml(&template).expect("template should serialize");
        alien_cloudformation::test_utils::cfn_lint(&yaml).assert_ok("parameter updates");
    }
}

/// A container that declares resource ranges leaves the machine list open (the right machines
/// depend on the chosen resources), so the machine override has no `AllowedValues`. It is still
/// inserted into the verified registration's JSON text, which refuses a parameter that could
/// hold a quote, so the generator must give it the text pattern instead.
#[test]
fn machine_override_without_a_machine_list_still_converts_to_a_verified_intent() {
    use alien_core::{
        Container, ContainerCode, ContainerResourceChoices, RemoteStackManagement,
        ResourceChoiceRange, ResourceSpec,
    };

    let mut container = Container::new("api".to_string())
        .cluster("compute".to_string())
        .code(ContainerCode::Image {
            image: "example.com/api:1".to_string(),
        })
        .cpu(ResourceSpec {
            min: "0.25".into(),
            desired: "1".into(),
        })
        .memory(ResourceSpec {
            min: "512Mi".into(),
            desired: "1Gi".into(),
        })
        .permissions("execution".to_string())
        .build();
    container.resource_choices = Some(ContainerResourceChoices {
        cpu: Some(ResourceChoiceRange {
            min: "0.25".into(),
            max: "2".into(),
            default: "1".into(),
        }),
        memory: Some(ResourceChoiceRange {
            min: "512Mi".into(),
            max: "4Gi".into(),
            default: "1Gi".into(),
        }),
    });
    let stack = Stack::new("open-machine-list".to_string())
        .add(
            RemoteStackManagement::new("management".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            ComputeCluster::new("compute".to_string())
                .capacity_group(group(
                    "general",
                    CapacityGroupScalePolicy::Fixed {
                        machines: range(1, 3, 1),
                    },
                ))
                .build(),
            ResourceLifecycle::Frozen,
        )
        .add(container, ResourceLifecycle::Live)
        .build();
    let settings = StackSettings {
        compute: Some(ComputeSettings {
            containers: Default::default(),
            pools: [(
                "general".to_string(),
                ComputePoolSelection::Fixed {
                    machines: 1,
                    machine: None,
                    failure_domains: None,
                    data_disk_gib: None,
                },
            )]
            .into_iter()
            .collect(),
        }),
        ..StackSettings::default()
    };
    let mut registry = CfRegistry::built_in();
    registry.register(
        ComputeCluster::RESOURCE_TYPE,
        Platform::Aws,
        ComputeClusterEmitter,
    );
    registry.register(
        Container::RESOURCE_TYPE,
        Platform::Aws,
        ComputeClusterEmitter,
    );
    let mut template = generate_cloudformation_template(
        &stack,
        CloudFormationOptions {
            pins: alien_core::SetupPins::compiled_in(),
            registry: &registry,
            source_stack: &stack,
            target: CloudFormationTarget::Aws,
            stack_settings: settings,
            setup_target: "aws".to_string(),
            setup_fingerprint: "test".to_string(),
            setup_fingerprint_version: 1,
            registration: RegistrationMode::CustomResource {
                lambda_arn: "arn:aws:lambda:us-east-1:123456789012:function:register".to_string(),
                callback_url: None,
            },
            description: None,
            management_trust: Default::default(),
        },
    )
    .expect("template should render");
    let machine = &template.parameters["ComputeGeneralMachine"];
    assert!(machine.allowed_values.is_none(), "the list is open here");
    assert!(
        machine.allowed_pattern.is_some(),
        "an open machine override must exclude quotes and control characters"
    );
    alien_cloudformation::add_verified_setup_intent(&mut template)
        .expect("the verified intent accepts the machine override");
}

/// Installs choose a pool's machine by parameter, and CloudFormation refuses a stack update whose
/// parameter value is not in `AllowedValues`. A machine too small for the daemons next to a
/// container replica stays listed, because an install may run on it; registration refuses it for
/// a new install.
#[test]
fn the_machine_list_keeps_a_machine_without_daemon_room() {
    use alien_core::{Container, ContainerCode, Daemon, DaemonCode, ResourceSpec};

    let spec = |value: &str| ResourceSpec {
        min: value.to_string(),
        desired: value.to_string(),
    };
    let mut worker = Container::new("worker".to_string())
        .cluster("compute".to_string())
        .code(ContainerCode::Image {
            image: "example.com/worker:1".to_string(),
        })
        .cpu(spec("2"))
        .memory(spec("2Gi"))
        .permissions("execution".to_string())
        .build();
    worker.replicas = Some(1);
    let agent = Daemon::new("agent".to_string())
        .cluster("compute".to_string())
        .code(DaemonCode::Image {
            image: "example.com/agent:1".to_string(),
        })
        .cpu(spec("2"))
        .memory(spec("1Gi"))
        .permissions("execution".to_string())
        .build();
    let stack = Stack::new("short-pool".to_string())
        .add(
            ComputeCluster::new("compute".to_string())
                .capacity_group(group(
                    "general",
                    CapacityGroupScalePolicy::Fixed {
                        machines: range(1, 3, 2),
                    },
                ))
                .build(),
            ResourceLifecycle::Frozen,
        )
        .add(worker, ResourceLifecycle::Live)
        .add(agent, ResourceLifecycle::Live)
        .build();
    let settings = StackSettings {
        compute: Some(ComputeSettings {
            containers: Default::default(),
            pools: [(
                "general".to_string(),
                ComputePoolSelection::Fixed {
                    machines: 2,
                    machine: None,
                    failure_domains: None,
                    data_disk_gib: None,
                },
            )]
            .into(),
        }),
        ..StackSettings::default()
    };
    let mut registry = CfRegistry::built_in();
    for resource_type in [
        ComputeCluster::RESOURCE_TYPE,
        Container::RESOURCE_TYPE,
        Daemon::RESOURCE_TYPE,
    ] {
        registry.register(resource_type, Platform::Aws, ComputeClusterEmitter);
    }
    let template = generate_cloudformation_template(
        &stack,
        CloudFormationOptions {
            pins: alien_core::SetupPins::compiled_in(),
            registry: &registry,
            source_stack: &stack,
            target: CloudFormationTarget::Aws,
            stack_settings: settings,
            setup_target: "aws".to_string(),
            setup_fingerprint: "test".to_string(),
            setup_fingerprint_version: 1,
            registration: RegistrationMode::CustomResource {
                lambda_arn: "arn:aws:lambda:us-east-1:123456789012:function:register".to_string(),
                callback_url: None,
            },
            description: None,
            management_trust: Default::default(),
        },
    )
    .expect("template should render");
    let allowed = template.parameters["ComputeGeneralMachine"]
        .allowed_values
        .as_ref()
        .expect("the machine list is closed here");
    for machine in ["m7g.xlarge", "m7g.2xlarge", ""] {
        assert!(
            allowed.contains(&CfExpression::from(machine)),
            "{machine:?} is missing from {allowed:?}"
        );
    }
    assert!(!allowed.contains(&CfExpression::from("m7g.large")));
}
