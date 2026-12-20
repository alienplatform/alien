//! Zones for a created network that offer the selected machines.
//!
//! An installed stack keeps `SelectZonesForMachines` at its default, so its subnets must resolve
//! to exactly the zones they had before the parameter existed (`Fn::Select` over `Fn::GetAZs`):
//! CloudFormation replaces a subnet whose zone changes. To check a rendered template against AWS,
//! create a stack from the previous release's template, then create a change set to this one with
//! the same parameters and confirm it modifies no subnet.

use super::helpers::{resolve, Declined};
use alien_cloudformation::{
    generate_cloudformation_template, to_yaml, CfEmitter, CfExpression, CfRegistry, CfResource,
    CfTemplate, CloudFormationOptions, CloudFormationTarget, RegistrationMode,
};
use alien_core::{
    import::EmitContext, CapacityGroup, CapacityGroupScalePolicy, ComputeChoiceRange,
    ComputeCluster, ComputePoolSelection, ComputeSettings, Network, NetworkSettings, Platform,
    ResourceLifecycle, Result, SetupManagement, Stack, StackSettings,
};
use std::collections::HashMap;

const CONDITION: &str = "NetworkCreateSelectsZonesForMachines";

/// Stands in for the compute-cluster emitter, which this crate does not ship.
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

fn pool(group_id: &str, instance_type: &str) -> CapacityGroup {
    CapacityGroup {
        group_id: group_id.to_string(),
        instance_type: Some(instance_type.to_string()),
        profile: None,
        min_size: 1,
        max_size: 2,
        scale_policy: Some(CapacityGroupScalePolicy::Fixed {
            machines: ComputeChoiceRange {
                min: 1,
                max: 2,
                default: 1,
            },
        }),
        nested_virtualization: None,
        data_disk_gib_range: None,
    }
}

fn stack(with_compute: bool) -> Stack {
    let network = Network::new("default-network".to_string())
        .settings(NetworkSettings::Create {
            cidr: None,
            availability_zones: 2,
        })
        .build();
    let mut stack = Stack::new("zones".to_string()).add(network, ResourceLifecycle::Frozen);
    if with_compute {
        stack = stack.add(
            ComputeCluster::new("compute".to_string())
                .capacity_group(pool("general", "m7g.large"))
                .capacity_group(pool("system", "c8id.2xlarge"))
                .build(),
            ResourceLifecycle::Frozen,
        );
    }
    stack.build()
}

/// `general` is chosen at install; `system` runs the machine its capacity group names.
fn settings() -> StackSettings {
    StackSettings {
        network: Some(NetworkSettings::Create {
            cidr: None,
            availability_zones: 2,
        }),
        compute: Some(ComputeSettings {
            containers: Default::default(),
            pools: [(
                "general".to_string(),
                ComputePoolSelection::Fixed {
                    machines: 1,
                    machine: Some("m8id.2xlarge".to_string()),
                    failure_domains: None,
                    data_disk_gib: None,
                },
            )]
            .into_iter()
            .collect(),
        }),
        ..StackSettings::default()
    }
}

fn render(
    stack: &Stack,
    target: CloudFormationTarget,
    setup_target: &str,
    settings: StackSettings,
) -> (CfTemplate, String) {
    let mut registry = CfRegistry::built_in();
    registry.register(
        ComputeCluster::RESOURCE_TYPE,
        Platform::Aws,
        ComputeClusterEmitter,
    );
    let template = generate_cloudformation_template(
        stack,
        CloudFormationOptions {
            pins: alien_core::SetupPins::compiled_in(),
            registry: &registry,
            source_stack: stack,
            target,
            stack_settings: settings,
            setup_target: setup_target.to_string(),
            setup_fingerprint: "test".to_string(),
            setup_fingerprint_version: 1,
            registration: RegistrationMode::OutputsFallback,
            description: Some("zones".to_string()),
            management_trust: Default::default(),
        },
    )
    .expect("template should render");
    let yaml = to_yaml(&template).expect("template should serialize");
    alien_cloudformation::test_utils::cfn_lint(&yaml).assert_ok("zones");
    (template, yaml)
}

fn subnets(template: &CfTemplate) -> Vec<(&String, &CfResource)> {
    let subnets: Vec<_> = template
        .resources
        .iter()
        .filter(|(_, resource)| resource.resource_type == "AWS::EC2::Subnet")
        .collect();
    assert_eq!(
        subnets.len(),
        6,
        "public and private subnets in three slots"
    );
    subnets
}

fn json(expression: &CfExpression) -> serde_json::Value {
    serde_json::to_value(expression).expect("expression serializes")
}

#[test]
fn an_installed_stack_keeps_its_zones_and_a_new_install_takes_the_lookups() {
    let (template, yaml) = render(&stack(true), CloudFormationTarget::Aws, "aws", settings());
    insta::assert_snapshot!("aws_network_create_select_zones", yaml);

    let parameter = serde_json::to_value(&template.parameters["SelectZonesForMachines"])
        .expect("parameter serializes");
    assert_eq!(parameter["Default"], "false");
    assert_eq!(
        parameter["AllowedValues"],
        serde_json::json!(["false", "true"])
    );
    assert_eq!(
        json(&template.conditions[CONDITION]),
        serde_json::json!({"Fn::And": [
            {"Fn::Equals": [{"Ref": "NetworkMode"}, "create-new"]},
            {"Fn::Equals": [{"Ref": "SelectZonesForMachines"}, "true"]},
        ]})
    );

    for (id, subnet) in subnets(&template) {
        let slot: usize = id
            .chars()
            .last()
            .and_then(|digit| digit.to_digit(10))
            .expect("subnet ids end in their slot") as usize
            - 1;
        let zone = &subnet.properties["AvailabilityZone"];
        let installed = resolve(
            zone,
            &HashMap::from([(CONDITION, false)]),
            Declined::Removed,
        )
        .expect("zone resolves");
        assert_eq!(
            json(&installed),
            serde_json::json!({"Fn::Select": [slot, {"Fn::GetAZs": {"Ref": "AWS::Region"}}]}),
            "{id}"
        );
        let new = resolve(zone, &HashMap::from([(CONDITION, true)]), Declined::Removed)
            .expect("zone resolves");
        assert_eq!(
            json(&new),
            serde_json::json!({"Fn::Select": [slot, {"Fn::Split": [",",
                {"Fn::GetAtt": ["MachineAvailabilityZones", "ZoneNames"]}]}]}),
            "{id}"
        );
    }

    let lookup = &template.resources["MachineAvailabilityZones"];
    assert_eq!(lookup.resource_type, "Custom::MachineAvailabilityZones");
    assert_eq!(
        json(&lookup.properties["InstanceTypes"]),
        serde_json::json!([{"Ref": "ComputeGeneralMachine"}, "c8id.2xlarge"])
    );
    assert_eq!(
        json(&lookup.properties["RequestedCount"]),
        serde_json::json!({"Ref": "AvailabilityZones"})
    );
    for id in [
        "MachineAvailabilityZones",
        "MachineAvailabilityZonesFunction",
        "MachineAvailabilityZonesRole",
        "MachineAvailabilityZonesLogs",
    ] {
        assert_eq!(
            template.resources[id].condition.as_deref(),
            Some(CONDITION),
            "{id} exists only for a new install that selects zones"
        );
    }
    let role = json(&template.resources["MachineAvailabilityZonesRole"].properties["Policies"]);
    assert_eq!(
        role[0]["PolicyDocument"]["Statement"][0]["Action"],
        serde_json::json!([
            "ec2:DescribeAvailabilityZones",
            "ec2:DescribeInstanceTypeOfferings"
        ])
    );
}

#[test]
fn a_network_without_machines_on_kubernetes_or_not_created_by_setup_offers_no_selection() {
    for (template, case) in [
        (
            render(&stack(false), CloudFormationTarget::Aws, "aws", settings()).0,
            "no compute",
        ),
        (
            render(&stack(true), CloudFormationTarget::Eks, "eks", settings()).0,
            "kubernetes",
        ),
        (
            render(
                &stack(true),
                CloudFormationTarget::Aws,
                "aws",
                StackSettings {
                    setup_management: SetupManagement::Automatic,
                    ..settings()
                },
            )
            .0,
            "a network setup does not create",
        ),
    ] {
        assert!(
            !template.parameters.contains_key("SelectZonesForMachines"),
            "{case}"
        );
        assert!(!template.conditions.contains_key(CONDITION), "{case}");
        assert!(
            !template.resources.contains_key("MachineAvailabilityZones"),
            "{case}"
        );
    }
}
