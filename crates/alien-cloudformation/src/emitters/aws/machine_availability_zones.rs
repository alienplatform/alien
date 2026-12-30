//! Zones for a created network that offer every machine type the install selected.
//!
//! Setup turns this on for a new install with `SelectZonesForMachines=true`. An installed stack
//! keeps the parameter's default, `false`, so its subnets keep the zones `Fn::GetAZs` gave them.
use crate::{
    emitters::aws::helpers::{get_azs, select, service_trust_policy, tags},
    template::{CfExpression, CfResource},
};
use alien_core::{
    import::EmitContext, ComputeCluster, Network, NetworkSettings, Stack, AWS_LOG_RETENTION_DAYS,
};

pub(crate) const PARAMETER: &str = "SelectZonesForMachines";
pub(crate) const CONDITION: &str = "NetworkCreateSelectsZonesForMachines";
const LOOKUP_ID: &str = "MachineAvailabilityZones";
const HANDLER: &str = include_str!("machine_availability_zones.py");

/// Whether the template offers `SelectZonesForMachines`: it creates the network and the machines
/// that run in it. Kubernetes targets ignore the stack's compute pools.
pub(crate) fn required(stack: &Stack, targets_kubernetes: bool) -> bool {
    !targets_kubernetes
        && stack
            .resources()
            .any(|(_, entry)| entry.config.downcast_ref::<ComputeCluster>().is_some())
        && stack.resources().any(|(_, entry)| {
            entry
                .config
                .downcast_ref::<Network>()
                .is_some_and(|network| matches!(network.settings, NetworkSettings::Create { .. }))
        })
}

/// The name of the zone at `index` for a created subnet: the lookup's when the install selects
/// zones for its machines, else the region's.
pub(crate) fn zone(ctx: &EmitContext<'_>, index: usize) -> CfExpression {
    let region_zone = select(index, get_azs());
    if !required(ctx.stack, ctx.targets_kubernetes) {
        return region_zone;
    }
    // Custom-resource attributes are strings; split the comma-joined names before selecting.
    CfExpression::if_(
        CONDITION,
        select(
            index,
            CfExpression::object([(
                "Fn::Split",
                CfExpression::list([
                    CfExpression::from(","),
                    CfExpression::get_att(LOOKUP_ID, "ZoneNames"),
                ]),
            )]),
        ),
        region_zone,
    )
}

/// The lookup and the function behind it. Empty unless [`required`].
pub(crate) fn resources(ctx: &EmitContext<'_>) -> Vec<CfResource> {
    if !required(ctx.stack, ctx.targets_kubernetes) {
        return Vec::new();
    }
    let mut logs = CfResource::new(
        format!("{LOOKUP_ID}Logs"),
        "AWS::Logs::LogGroup".to_string(),
    );
    logs.properties.insert(
        "RetentionInDays".to_string(),
        CfExpression::Integer(AWS_LOG_RETENTION_DAYS.into()),
    );
    let mut role = CfResource::new(format!("{LOOKUP_ID}Role"), "AWS::IAM::Role".to_string());
    role.properties.insert(
        "AssumeRolePolicyDocument".to_string(),
        service_trust_policy(["lambda.amazonaws.com"]),
    );
    role.properties.insert(
        "Policies".to_string(),
        CfExpression::list([CfExpression::object([
            ("PolicyName", CfExpression::from("availability-zone-lookup")),
            (
                "PolicyDocument",
                CfExpression::object([
                    ("Version", CfExpression::from("2012-10-17")),
                    (
                        "Statement",
                        CfExpression::list([
                            CfExpression::object([
                                ("Effect", CfExpression::from("Allow")),
                                (
                                    "Action",
                                    CfExpression::list([
                                        CfExpression::from("ec2:DescribeAvailabilityZones"),
                                        CfExpression::from("ec2:DescribeInstanceTypeOfferings"),
                                    ]),
                                ),
                                ("Resource", CfExpression::from("*")),
                            ]),
                            CfExpression::object([
                                ("Effect", CfExpression::from("Allow")),
                                (
                                    "Action",
                                    CfExpression::list([
                                        CfExpression::from("logs:CreateLogStream"),
                                        CfExpression::from("logs:PutLogEvents"),
                                    ]),
                                ),
                                (
                                    "Resource",
                                    CfExpression::get_att(format!("{LOOKUP_ID}Logs"), "Arn"),
                                ),
                            ]),
                        ]),
                    ),
                ]),
            ),
        ])]),
    );
    let mut function = CfResource::new(
        format!("{LOOKUP_ID}Function"),
        "AWS::Lambda::Function".to_string(),
    );
    // No FunctionName: a generated one fits Lambda's 64-character limit for any stack name. The
    // function then logs to the declared group, which carries the retention.
    function.properties.insert(
        "LoggingConfig".to_string(),
        CfExpression::object([("LogGroup", CfExpression::ref_(format!("{LOOKUP_ID}Logs")))]),
    );
    function.properties.insert(
        "Role".to_string(),
        CfExpression::get_att(format!("{LOOKUP_ID}Role"), "Arn"),
    );
    function
        .properties
        .insert("Runtime".to_string(), CfExpression::from("python3.13"));
    function
        .properties
        .insert("Handler".to_string(), CfExpression::from("index.handler"));
    function
        .properties
        .insert("Timeout".to_string(), CfExpression::from(60u8));
    function.properties.insert(
        "Code".to_string(),
        CfExpression::object([("ZipFile", CfExpression::from(HANDLER))]),
    );
    let mut lookup = CfResource::new(
        LOOKUP_ID.to_string(),
        "Custom::MachineAvailabilityZones".to_string(),
    );
    lookup.properties.insert(
        "ServiceToken".to_string(),
        CfExpression::get_att(format!("{LOOKUP_ID}Function"), "Arn"),
    );
    lookup.properties.insert(
        "RequestedCount".to_string(),
        CfExpression::ref_("AvailabilityZones"),
    );
    lookup
        .properties
        .insert("InstanceTypes".to_string(), instance_types(ctx));
    let mut resources = vec![logs, role, function, lookup];
    for resource in &mut resources {
        resource.condition = Some(CONDITION.to_string());
        if resource.logical_id != LOOKUP_ID {
            resource.properties.insert("Tags".to_string(), tags(ctx));
        }
    }
    resources
}

/// One machine type per runtime pool. A pool the template lets the installer choose for reads its
/// `Compute<Pool>Machine` parameter, where empty means the machine is chosen at registration and
/// constrains nothing here; any other pool runs the machine its capacity group names.
fn instance_types(ctx: &EmitContext<'_>) -> CfExpression {
    let mut groups: Vec<_> = ctx
        .stack
        .resources()
        .filter_map(|(_, entry)| entry.config.downcast_ref::<ComputeCluster>())
        .flat_map(|cluster| &cluster.capacity_groups)
        .collect();
    groups.sort_by(|left, right| left.group_id.cmp(&right.group_id));
    CfExpression::list(groups.into_iter().filter_map(|group| {
        let chosen_by_installer = ctx
            .stack_settings
            .compute
            .as_ref()
            .is_some_and(|compute| compute.pools.contains_key(&group.group_id));
        if chosen_by_installer {
            Some(CfExpression::ref_(
                crate::generator::compute_machine_parameter_name(&group.group_id),
            ))
        } else {
            group.instance_type.as_deref().map(CfExpression::from)
        }
    }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn lookup_handler_selects_keeps_and_refuses_zones() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let output = std::process::Command::new("python3")
            .arg(root.join("tests/handlers/machine_availability_zones_test.py"))
            .arg(root.join("src/emitters/aws/machine_availability_zones.py"))
            .output()
            .expect("Python is required for the embedded setup handler test");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
