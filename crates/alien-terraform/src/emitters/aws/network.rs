//! AWS Network — VPC + subnets + NAT + IGW + security group.
//!
//! Three modes:
//!
//! * `UseDefault` — declare the account's default VPC and subnets as data
//!   sources. The shared network helpers (`vpc_id_expr`,
//!   `private_subnet_ids_expr`) resolve to them, so any emitter placing
//!   resources in this network can reference them.
//! * `ByoVpcAws` — emit nothing (existing network IDs are passed via variables; the
//!   variables themselves are added to `variables.tf` via the
//!   generator's per-target variables list).
//! * `Create` — full topology: VPC, public + private subnets across N
//!   AZs (`for_each = data.aws_availability_zones`), IGW, NAT gateway,
//!   route tables, default routes, subnet associations, security group,
//!   and the VPC's flow log.

use crate::{
    block::{attr, resource_block},
    emitter::{TfEmitter, TfFragment},
    emitters::aws::helpers::{
        downcast, nested_block, private_subnet_ids_expr, required_label, tags, vpc_id_expr,
    },
    expr,
};
use alien_core::{
    import::EmitContext, ComputeCluster, ErrorData, Network, NetworkSettings, Result, Sandbox,
};
use alien_error::AlienError;
use hcl::{expr::Expression, Structure};

#[derive(Debug, Clone, Copy, Default)]
pub struct AwsNetworkEmitter;

impl TfEmitter for AwsNetworkEmitter {
    fn emit(&self, ctx: &EmitContext<'_>) -> Result<TfFragment> {
        let network = downcast::<Network>(ctx, Network::RESOURCE_TYPE)?;
        let label = required_label(ctx)?;

        let mut fragment = match &network.settings {
            // Every consumer of a static default network (setup-owned databases, managed EKS,
            // compute clusters) reads the VPC through `helpers::vpc_id_expr` and friends, which
            // resolve to these data sources unconditionally. Declaring them only for some
            // consumers leaves the others referencing undeclared addresses.
            NetworkSettings::UseDefault => Ok(default_network_data(label, None)),
            NetworkSettings::ByoVpcAws { .. } => {
                // Declare the availability-zones data source so the
                // `availabilityZones` field in import data resolves —
                // the existing topology itself is supplied via variables.
                let mut fragment = TfFragment::default();
                fragment.data_blocks.push(crate::block::data_block(
                    "aws_availability_zones",
                    "available",
                    [attr("state", Expression::String("available".to_string()))],
                ));
                Ok(fragment)
            }
            NetworkSettings::Create {
                cidr,
                availability_zones,
            } => {
                let mut fragment = create_topology(ctx, label, cidr.clone(), *availability_zones);
                if stack_has_retained_database(ctx) {
                    // A retained Aurora cluster or ElastiCache group keeps network interfaces in
                    // the private subnets, and AWS refuses to delete a subnet or VPC that still
                    // has them. Keep the VPC and those subnets, like Azure keeps its resource
                    // group. Gateways, route tables and the workload security group go.
                    let private = format!("{label}_private");
                    fragment.retain_resources(|kind, name| {
                        (kind == "aws_vpc" && name == label)
                            || (kind == "aws_subnet" && name == private)
                    });
                }
                if stack_needs_default_network_data(ctx) {
                    fragment.extend(default_network_data(
                        label,
                        Some("var.network_mode == \"use-default\" ? 1 : 0"),
                    ));
                }
                Ok(fragment)
            }
            NetworkSettings::ByoVpcGcp { .. } | NetworkSettings::ByoVnetAzure { .. } => {
                Err(AlienError::new(ErrorData::OperationNotSupported {
                    operation: "generate_terraform_module".to_string(),
                    reason: "AWS Terraform network emitter received non-AWS network settings"
                        .to_string(),
                }))
            }
        }?;
        if has_sandboxes(ctx) {
            fragment.extend(network_validation(ctx, label)?);
        }
        Ok(fragment)
    }

    fn emit_import_ref(&self, ctx: &EmitContext<'_>) -> Result<Expression> {
        let network = downcast::<Network>(ctx, Network::RESOURCE_TYPE)?;
        let label = required_label(ctx)?;
        let sandbox_network = if has_sandboxes(ctx) {
            expr::object([
                ("sandboxSubnetIds", sandbox_subnet_ids(ctx)?),
                ("gatewaySubnetIds", if needs_gateway(ctx) { gateway_subnet_ids(ctx)? } else { Expression::from(Vec::<Expression>::new()) }),
                ("sandboxCidrs", expr::raw(format!("data.aws_subnet.{label}_sandbox[*].cidr_block"))),
                ("gatewayCidrs", if needs_gateway(ctx) { expr::raw(format!("data.aws_subnet.{label}_sandbox_gateway[*].cidr_block")) } else { Expression::from(Vec::<Expression>::new()) }),
                ("workloadCidrs", if needs_gateway(ctx) { expr::raw(format!("data.aws_subnet.{label}_private[*].cidr_block")) } else { Expression::from(Vec::<Expression>::new()) }),
                ("vpcCidrs", expr::raw(format!("[for association in data.aws_vpc.{label}_sandbox_vpc.cidr_block_associations : association.cidr_block]"))),
            ])
        } else {
            Expression::Null
        };
        Ok(match &network.settings {
            NetworkSettings::UseDefault => expr::object([
                ("vpcId", Expression::Null),
                ("cidrBlock", Expression::Null),
                ("internetGatewayId", Expression::Null),
                ("natGatewayId", Expression::Null),
                ("eipAllocationId", Expression::Null),
                ("publicSubnetIds", Expression::Array(vec![])),
                ("privateSubnetIds", Expression::Array(vec![])),
                ("publicRouteTableId", Expression::Null),
                ("privateRouteTableId", Expression::Null),
                ("securityGroupId", Expression::Null),
                ("availabilityZones", Expression::Array(vec![])),
                ("isByoVpc", Expression::Bool(true)),
                ("sandboxNetwork", sandbox_network.clone()),
            ]),
            NetworkSettings::ByoVpcAws { .. } => expr::object([
                ("vpcId", expr::raw(format!("var.{label}_vpc_id"))),
                ("cidrBlock", Expression::Null),
                ("internetGatewayId", Expression::Null),
                ("natGatewayId", Expression::Null),
                ("eipAllocationId", Expression::Null),
                (
                    "publicSubnetIds",
                    expr::raw(format!("compact([for id in var.{label}_public_subnet_ids : trimspace(id)])")),
                ),
                (
                    "privateSubnetIds",
                    expr::raw(format!("compact([for id in var.{label}_private_subnet_ids : trimspace(id)])")),
                ),
                ("publicRouteTableId", Expression::Null),
                ("privateRouteTableId", Expression::Null),
                (
                    "securityGroupId",
                    expr::raw(format!("try(compact([for id in var.{label}_security_group_ids : trimspace(id)])[0], null)")),
                ),
                (
                    "availabilityZones",
                    expr::raw("data.aws_availability_zones.available.names"),
                ),
                ("isByoVpc", Expression::Bool(true)),
                ("sandboxNetwork", sandbox_network.clone()),
            ]),
            NetworkSettings::Create { .. } => expr::object([
                ("sandboxNetwork", sandbox_network.clone()),
                ("vpcId", expr::raw(format!(
                    "var.network_mode == \"create-new\" ? aws_vpc.{label}[0].id : var.network_mode == \"use-existing\" ? var.vpc_id : null"
                ))),
                (
                    "cidrBlock",
                    expr::raw(format!(
                        "var.network_mode == \"create-new\" ? aws_vpc.{label}[0].cidr_block : null"
                    )),
                ),
                (
                    "internetGatewayId",
                    expr::raw(format!(
                        "var.network_mode == \"create-new\" ? aws_internet_gateway.{label}[0].id : null"
                    )),
                ),
                (
                    "natGatewayId",
                    expr::raw(format!(
                        "var.network_mode == \"create-new\" ? aws_nat_gateway.{label}[0].id : null"
                    )),
                ),
                (
                    "eipAllocationId",
                    expr::raw(format!(
                        "var.network_mode == \"create-new\" ? aws_eip.{label}_nat[0].id : null"
                    )),
                ),
                (
                    "egressPublicIps",
                    expr::raw(format!(
                        "var.network_mode == \"create-new\" ? [aws_eip.{label}_nat[0].public_ip] : []"
                    )),
                ),
                (
                    "publicSubnetIds",
                    expr::raw(format!(
                        "var.network_mode == \"create-new\" ? aws_subnet.{label}_public[*].id : var.network_mode == \"use-existing\" ? compact([for id in var.public_subnet_ids : trimspace(id)]) : []"
                    )),
                ),
                (
                    "privateSubnetIds",
                    expr::raw(format!(
                        "var.network_mode == \"create-new\" ? aws_subnet.{label}_private[*].id : var.network_mode == \"use-existing\" ? compact([for id in var.private_subnet_ids : trimspace(id)]) : []"
                    )),
                ),
                (
                    "publicRouteTableId",
                    expr::raw(format!(
                        "var.network_mode == \"create-new\" ? aws_route_table.{label}_public[0].id : null"
                    )),
                ),
                (
                    "privateRouteTableId",
                    expr::raw(format!(
                        "var.network_mode == \"create-new\" ? aws_route_table.{label}_private[0].id : null"
                    )),
                ),
                (
                    "securityGroupId",
                    expr::raw(format!(
                        "var.network_mode == \"create-new\" ? aws_security_group.{label}_workload[0].id : var.network_mode == \"use-existing\" ? try(compact([for id in var.security_group_ids : trimspace(id)])[0], null) : null"
                    )),
                ),
                (
                    "availabilityZones",
                    // Without zone selection this is the region's first zone names, which existing
                    // registrations hold: the zones of the subnets would change them.
                    expr::raw(format!(
                        "var.network_mode == \"use-default\" ? [] : {}slice(data.aws_availability_zones.available.names, 0, {})",
                        if selects_zones_for_machines(ctx.stack, ctx.targets_kubernetes) {
                            format!("var.network_mode == \"create-new\" && var.select_zones_for_machines ? aws_subnet.{label}_private[*].availability_zone : ")
                        } else {
                            String::new()
                        },
                        cmp_az_count_expr(&network.settings)
                    )),
                ),
                (
                    "isByoVpc",
                    expr::raw("var.network_mode != \"create-new\""),
                ),
            ]),
            NetworkSettings::ByoVpcGcp { .. } | NetworkSettings::ByoVnetAzure { .. } => {
                unreachable!("validated in emit")
            }
        })
    }
}

fn stack_has_managed_eks(ctx: &EmitContext<'_>) -> bool {
    ctx.stack.resources().any(|(_, entry)| {
        entry.lifecycle == alien_core::ResourceLifecycle::Frozen
            && entry
                .config
                .downcast_ref::<alien_core::KubernetesCluster>()
                .is_some_and(|cluster| {
                    cluster.provider == alien_core::KubernetesClusterProvider::Eks
                        && cluster.ownership == alien_core::KubernetesClusterOwnership::Managed
                })
    })
}

/// Whether the stack has a frozen Postgres or Redis, whose data survives uninstall.
fn stack_has_retained_database(ctx: &EmitContext<'_>) -> bool {
    ctx.stack.resources().any(|(_, entry)| {
        entry.lifecycle == alien_core::ResourceLifecycle::Frozen
            && (entry
                .config
                .downcast_ref::<alien_core::Postgres>()
                .is_some()
                || entry.config.downcast_ref::<alien_core::Redis>().is_some())
    })
}

fn stack_needs_default_network_data(ctx: &EmitContext<'_>) -> bool {
    stack_has_managed_eks(ctx)
        || ctx.stack.resources().any(|(_, entry)| {
            entry.lifecycle == alien_core::ResourceLifecycle::Frozen
                && (entry
                    .config
                    .downcast_ref::<alien_core::Postgres>()
                    .is_some()
                    || entry.config.downcast_ref::<alien_core::Redis>().is_some())
        })
}

/// Data sources used by setup-owned resources when the customer chooses the account's default
/// VPC. Dynamic setup modules gate them by network mode; a statically default network reads them
/// unconditionally.
fn default_network_data(label: &str, count: Option<&str>) -> TfFragment {
    let mut vpc_attributes = Vec::new();
    if let Some(count) = count {
        vpc_attributes.push(attr("count", expr::raw(count)));
    }
    // `aws_vpcs` lists VPC IDs with DescribeVpcs only. The `aws_vpc` data source would also call
    // DescribeVpcAttribute, which needs a grant on the untagged default VPC.
    vpc_attributes.push(nested_block(
        "filter",
        vec![
            attr("name", Expression::String("is-default".to_string())),
            attr("values", expr::raw("[\"true\"]")),
        ],
    ));

    let mut subnet_attributes = Vec::new();
    if let Some(count) = count {
        subnet_attributes.push(attr("count", expr::raw(count)));
    }
    let vpc_ref = if count.is_some() {
        format!("data.aws_vpcs.{label}_default[0].ids[0]")
    } else {
        format!("data.aws_vpcs.{label}_default.ids[0]")
    };
    subnet_attributes.push(nested_block(
        "filter",
        vec![
            attr("name", Expression::String("vpc-id".to_string())),
            attr("values", expr::raw(format!("[{vpc_ref}]"))),
        ],
    ));
    // Only the default subnets, one per availability zone. Subnets someone added to the default
    // VPC can share a zone with them, and a load balancer takes one subnet per zone.
    subnet_attributes.push(nested_block(
        "filter",
        vec![
            attr("name", Expression::String("default-for-az".to_string())),
            attr("values", expr::raw("[\"true\"]")),
        ],
    ));

    TfFragment::default()
        .with_data(crate::block::data_block(
            "aws_vpcs",
            &format!("{label}_default"),
            vpc_attributes,
        ))
        .with_data(crate::block::data_block(
            "aws_subnets",
            &format!("{label}_default"),
            subnet_attributes,
        ))
}

fn cmp_az_count_expr(settings: &NetworkSettings) -> u8 {
    if let NetworkSettings::Create {
        availability_zones, ..
    } = settings
    {
        *availability_zones
    } else {
        2
    }
}

/// Where the /24s of the created subnets start in the VPC's address space. Older modules numbered
/// public subnets from 0 and private subnets from the zone count, and the sandbox subnets below
/// start at 6 and 9. A subnet that exists keeps its range, so a subnet created next to it, on a
/// retried first apply or for a replaced or added zone, needs one that none of those ever hold.
const PUBLIC_SUBNETS: u8 = 16;
const PRIVATE_SUBNETS: u8 = 32;

fn create_topology(
    ctx: &EmitContext<'_>,
    label: &str,
    cidr: Option<String>,
    _az_count: u8,
) -> TfFragment {
    let mut fragment = TfFragment::default();
    let cidr = cidr.unwrap_or_else(|| "10.42.0.0/16".to_string());

    let mut zones = vec![attr("state", Expression::String("available".to_string()))];
    if stack_has_managed_eks(ctx) {
        // Filter before taking the requested number of zones, so the shared
        // network cannot leave EKS with only one supported availability zone.
        zones.push(attr(
            "exclude_zone_ids",
            expr::raw("var.unsupported_availability_zone_ids"),
        ));
    }
    fragment.data_blocks.push(crate::block::data_block(
        "aws_availability_zones",
        "available",
        zones,
    ));
    let selects_zones = selects_zones_for_machines(ctx.stack, ctx.targets_kubernetes);
    let zones = if selects_zones {
        fragment.extend(zone_selection(ctx, label));
        format!("local.{label}_zones")
    } else {
        "data.aws_availability_zones.available.names".to_string()
    };

    let mut vpc = vec![
        attr(
            "count",
            expr::raw("var.network_mode == \"create-new\" ? 1 : 0"),
        ),
        attr(
            "cidr_block",
            expr::raw(format!("var.vpc_cidr == \"\" ? \"{cidr}\" : var.vpc_cidr")),
        ),
        attr("enable_dns_support", Expression::Bool(true)),
        attr("enable_dns_hostnames", Expression::Bool(true)),
        attr("tags", tags(ctx, "network")),
    ];
    if selects_zones {
        vpc.push(nested_block(
            "lifecycle",
            vec![nested_block(
                "precondition",
                vec![
                    attr(
                        "condition",
                        expr::raw(format!(
                            "length(local.{label}_zones) >= var.availability_zones"
                        )),
                    ),
                    attr(
                        "error_message",
                        expr::template(format!(
                            "availability_zones is ${{var.availability_zones}}, but only ${{length(local.{label}_zones)}} zones offer every selected machine type: [${{join(\", \", local.{label}_zones)}}]. ${{join(\" \", [for machine, offered in local.{label}_machine_zones : \"${{machine}} is offered in [${{join(\", \", offered)}}].\"])}} Lower availability_zones, or choose a machine type offered in more zones."
                        )),
                    ),
                ],
            )],
        ));
    }
    fragment
        .resource_blocks
        .push(resource_block("aws_vpc", label, vpc));

    fragment.resource_blocks.push(resource_block(
        "aws_internet_gateway",
        label,
        [
            attr(
                "count",
                expr::raw("var.network_mode == \"create-new\" ? 1 : 0"),
            ),
            attr("vpc_id", expr::raw(format!("aws_vpc.{label}[0].id"))),
            attr("tags", tags(ctx, "network")),
        ],
    ));

    fragment.resource_blocks.push(resource_block(
        "aws_subnet",
        &format!("{label}_public"),
        [
            attr(
                "count",
                expr::raw(format!(
                    "var.network_mode == \"create-new\" ? var.availability_zones : 0"
                )),
            ),
            attr("vpc_id", expr::raw(format!("aws_vpc.{label}[0].id"))),
            attr(
                "cidr_block",
                expr::raw(format!(
                    "cidrsubnet(aws_vpc.{label}[0].cidr_block, 8, count.index + {PUBLIC_SUBNETS})"
                )),
            ),
            attr(
                "availability_zone",
                expr::raw(format!("{zones}[count.index]")),
            ),
            attr("map_public_ip_on_launch", Expression::Bool(true)),
            attr("tags", tags(ctx, "network")),
            existing_subnet_stays(&["availability_zone", "cidr_block"]),
        ],
    ));

    fragment.resource_blocks.push(resource_block(
        "aws_subnet",
        &format!("{label}_private"),
        [
            attr(
                "count",
                expr::raw("var.network_mode == \"create-new\" ? var.availability_zones : 0"),
            ),
            attr("vpc_id", expr::raw(format!("aws_vpc.{label}[0].id"))),
            attr(
                "cidr_block",
                expr::raw(format!(
                    "cidrsubnet(aws_vpc.{label}[0].cidr_block, 8, count.index + {PRIVATE_SUBNETS})"
                )),
            ),
            attr(
                "availability_zone",
                expr::raw(format!("{zones}[count.index]")),
            ),
            attr("tags", tags(ctx, "network")),
            existing_subnet_stays(&["availability_zone", "cidr_block"]),
        ],
    ));

    fragment.resource_blocks.push(resource_block(
        "aws_eip",
        &format!("{label}_nat"),
        [
            attr(
                "count",
                expr::raw("var.network_mode == \"create-new\" ? 1 : 0"),
            ),
            attr("domain", Expression::String("vpc".to_string())),
            attr("tags", tags(ctx, "network")),
        ],
    ));

    fragment.resource_blocks.push(resource_block(
        "aws_nat_gateway",
        label,
        [
            attr(
                "count",
                expr::raw("var.network_mode == \"create-new\" ? 1 : 0"),
            ),
            attr(
                "allocation_id",
                expr::raw(format!("aws_eip.{label}_nat[0].id")),
            ),
            attr(
                "subnet_id",
                expr::raw(format!("aws_subnet.{label}_public[0].id")),
            ),
            attr("tags", tags(ctx, "network")),
        ],
    ));

    fragment.resource_blocks.push(resource_block(
        "aws_route_table",
        &format!("{label}_public"),
        [
            attr(
                "count",
                expr::raw("var.network_mode == \"create-new\" ? 1 : 0"),
            ),
            attr("vpc_id", expr::raw(format!("aws_vpc.{label}[0].id"))),
            nested_block(
                "route",
                vec![
                    attr("cidr_block", Expression::String("0.0.0.0/0".to_string())),
                    attr(
                        "gateway_id",
                        expr::raw(format!("aws_internet_gateway.{label}[0].id")),
                    ),
                ],
            ),
            attr("tags", tags(ctx, "network")),
        ],
    ));

    let mut private_routes = vec![
        attr(
            "count",
            expr::raw("var.network_mode == \"create-new\" ? 1 : 0"),
        ),
        attr("vpc_id", expr::raw(format!("aws_vpc.{label}[0].id"))),
        nested_block(
            "route",
            vec![
                attr("cidr_block", Expression::String("0.0.0.0/0".to_string())),
                attr(
                    "nat_gateway_id",
                    expr::raw(format!("aws_nat_gateway.{label}[0].id")),
                ),
            ],
        ),
        attr("tags", tags(ctx, "network")),
    ];
    if selects_zones {
        // Existing subnets keep their zone, so a zone added later is picked without seeing
        // them. With zones chosen by machine type, an offering AWS added since install can
        // move a zone already in use to a later position; two subnets in one zone would
        // leave the deployment one zone short without saying so.
        private_routes.push(nested_block(
            "lifecycle",
            vec![nested_block(
                "precondition",
                vec![
                    attr(
                        "condition",
                        expr::raw(format!(
                            "!var.select_zones_for_machines || length(distinct(aws_subnet.{label}_private[*].availability_zone)) == length(aws_subnet.{label}_private[*].availability_zone)"
                        )),
                    ),
                    attr(
                        "error_message",
                        expr::template(format!(
                            "Private subnets would share an availability zone: [${{join(\", \", aws_subnet.{label}_private[*].availability_zone)}}]. Subnets that exist keep their zone, and the zones offering the selected machine types changed since they were created. Keep availability_zones at the number of subnets that exist."
                        )),
                    ),
                ],
            )],
        ));
    }
    fragment.resource_blocks.push(resource_block(
        "aws_route_table",
        &format!("{label}_private"),
        private_routes,
    ));

    for (kind, table_label) in [
        ("public", format!("{label}_public")),
        ("private", format!("{label}_private")),
    ] {
        let assoc_label = format!("{label}_{kind}");
        fragment.resource_blocks.push(resource_block(
            "aws_route_table_association",
            &assoc_label,
            [
                attr(
                    "count",
                    expr::raw("var.network_mode == \"create-new\" ? var.availability_zones : 0"),
                ),
                attr(
                    "subnet_id",
                    expr::raw(format!("aws_subnet.{label}_{kind}[count.index].id")),
                ),
                attr(
                    "route_table_id",
                    expr::raw(format!("aws_route_table.{table_label}[0].id")),
                ),
            ],
        ));
    }

    fragment.resource_blocks.push(resource_block(
        "aws_security_group",
        &format!("{label}_workload"),
        [
            attr(
                "count",
                expr::raw("var.network_mode == \"create-new\" ? 1 : 0"),
            ),
            attr(
                "name_prefix",
                crate::emitters::aws::helpers::resource_prefix_template("workload-"),
            ),
            attr(
                "description",
                Expression::String("Private workload security group".to_string()),
            ),
            attr("vpc_id", expr::raw(format!("aws_vpc.{label}[0].id"))),
            nested_block(
                "egress",
                vec![
                    attr(
                        "description",
                        Expression::String("Outbound workload traffic".to_string()),
                    ),
                    attr("from_port", Expression::Number(hcl::Number::from(0i64))),
                    attr("to_port", Expression::Number(hcl::Number::from(0i64))),
                    attr("protocol", Expression::String("-1".to_string())),
                    attr(
                        "cidr_blocks",
                        Expression::Array(vec![Expression::String("0.0.0.0/0".to_string())]),
                    ),
                ],
            ),
            attr("tags", tags(ctx, "network")),
        ],
    ));

    fragment
        .resource_blocks
        .extend(crate::emitters::aws::flow_logs::blocks(
            label,
            ctx.resource_id,
            "var.network_mode == \"create-new\" ? 1 : 0",
            expr::raw(format!("aws_vpc.{label}[0].id")),
            tags(ctx, "network"),
        ));

    if has_sandboxes(ctx) {
        let one = || {
            attr(
                "count",
                expr::raw("var.network_mode == \"create-new\" ? 1 : 0"),
            )
        };
        for (kind, offset) in [("sandbox", 6), ("sandbox_gateway", 9)] {
            if kind == "sandbox_gateway" && !needs_gateway(ctx) {
                continue;
            }
            let subnet_label = format!("{label}_{kind}");
            fragment.resource_blocks.push(resource_block(
                "aws_route_table",
                &subnet_label,
                [
                    one(),
                    attr("vpc_id", expr::raw(format!("aws_vpc.{label}[0].id"))),
                    attr("tags", tags(ctx, "network")),
                ],
            ));
            if kind == "sandbox_gateway" {
                fragment.resource_blocks.push(resource_block(
                    "aws_route",
                    &format!("{subnet_label}_nat"),
                    [
                        one(),
                        attr(
                            "route_table_id",
                            expr::raw(format!("aws_route_table.{subnet_label}[0].id")),
                        ),
                        attr("destination_cidr_block", Expression::from("0.0.0.0/0")),
                        attr(
                            "nat_gateway_id",
                            expr::raw(format!("aws_nat_gateway.{label}[0].id")),
                        ),
                    ],
                ));
            }
            fragment.resource_blocks.push(resource_block(
                "aws_subnet",
                &subnet_label,
                [
                    attr(
                        "count",
                        expr::raw(
                            "var.network_mode == \"create-new\" ? var.availability_zones : 0",
                        ),
                    ),
                    attr("vpc_id", expr::raw(format!("aws_vpc.{label}[0].id"))),
                    attr(
                        "cidr_block",
                        expr::raw(format!(
                            "cidrsubnet(aws_vpc.{label}[0].cidr_block, 8, count.index + {offset})"
                        )),
                    ),
                    attr(
                        "availability_zone",
                        expr::raw(format!("{zones}[count.index]")),
                    ),
                    attr("map_public_ip_on_launch", Expression::Bool(false)),
                    attr("tags", tags(ctx, "network")),
                    existing_subnet_stays(&["availability_zone"]),
                ],
            ));
            fragment.resource_blocks.push(resource_block(
                "aws_route_table_association",
                &subnet_label,
                [
                    attr(
                        "count",
                        expr::raw(
                            "var.network_mode == \"create-new\" ? var.availability_zones : 0",
                        ),
                    ),
                    attr(
                        "subnet_id",
                        expr::raw(format!("aws_subnet.{subnet_label}[count.index].id")),
                    ),
                    attr(
                        "route_table_id",
                        expr::raw(format!("aws_route_table.{subnet_label}[0].id")),
                    ),
                ],
            ));
        }
    }

    fragment
}

/// Subnets that exist keep their zone and address range: moving either replaces the subnet and
/// everything placed in it. Only subnets created from now on follow the zone choice below.
fn existing_subnet_stays(attributes: &[&str]) -> Structure {
    nested_block(
        "lifecycle",
        vec![attr(
            "ignore_changes",
            expr::raw(format!("[{}]", attributes.join(", "))),
        )],
    )
}

/// Whether the module offers `select_zones_for_machines`: it creates the network and the machines
/// that run in it. Kubernetes targets ignore the stack's compute pools.
pub(crate) fn selects_zones_for_machines(
    stack: &alien_core::Stack,
    targets_kubernetes: bool,
) -> bool {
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

/// The zones new subnets use, as `local.<label>_zones`.
///
/// With `var.select_zones_for_machines` (set by setup for new installs), only zones that offer
/// every machine type the deployment names, in the region's zone order. Otherwise the region's
/// zones, unchanged. A pool's machine comes from the deployment settings when the pool is listed
/// there, else from the stack's capacity group; an automatic pool has its machine chosen at
/// registration and constrains nothing here.
fn zone_selection(ctx: &EmitContext<'_>, label: &str) -> TfFragment {
    let mut fragment = TfFragment::default();
    let enabled = "var.select_zones_for_machines && var.network_mode == \"create-new\"";
    let declared = declared_machines(ctx)
        .into_iter()
        .map(|(pool, machine)| format!("\"{pool}\" = \"{machine}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let selected = if crate::generator::is_setup_only(ctx.stack, ctx.stack_settings) {
        "{}"
    } else {
        "{ for pool, selection in try(local.advanced_settings.compute.pools, {}) : pool => try(selection.machine, null) }"
    };
    // The settings variables are sensitive; machine type names are not, and the plan and its
    // error must show them. A plain value cannot be passed to nonsensitive() directly.
    fragment.locals.insert(
        format!("{label}_machine_types"),
        expr::raw(format!(
            "nonsensitive(sensitive({enabled} ? sort(distinct([for pool, machine in merge({{ {declared} }}, {selected}) : machine if machine != null && machine != \"\"])) : []))"
        )),
    );
    fragment.data_blocks.push(crate::block::data_block(
        "aws_ec2_instance_type_offerings",
        &format!("{label}_zones"),
        [
            attr("count", expr::raw(format!("{enabled} ? 1 : 0"))),
            attr(
                "location_type",
                Expression::String("availability-zone".to_string()),
            ),
            // Dynamic, so machine types unknown until apply defer this read instead of failing.
            crate::block::nested(filter_block(
                [
                    attr(
                        "for_each",
                        expr::raw(format!(
                            "length(local.{label}_machine_types) > 0 ? [local.{label}_machine_types] : []"
                        )),
                    ),
                    nested_block(
                        "content",
                        vec![
                            attr("name", Expression::String("instance-type".to_string())),
                            attr("values", expr::raw("filter.value")),
                        ],
                    ),
                ],
            )),
        ],
    ));
    fragment.locals.insert(
        format!("{label}_machine_zones"),
        expr::raw(format!(
            "{{ for machine in local.{label}_machine_types : machine => [for zone in data.aws_availability_zones.available.names : zone if contains([for index, location in data.aws_ec2_instance_type_offerings.{label}_zones[0].locations : location if data.aws_ec2_instance_type_offerings.{label}_zones[0].instance_types[index] == machine], zone)] }}"
        )),
    );
    fragment.locals.insert(
        format!("{label}_zones"),
        expr::raw(format!(
            "[for zone in data.aws_availability_zones.available.names : zone if alltrue([for machine in local.{label}_machine_types : contains(local.{label}_machine_zones[machine], zone)])]"
        )),
    );
    fragment
}

fn filter_block(body: impl IntoIterator<Item = Structure>) -> hcl::Block {
    let mut block = crate::block::block("dynamic", body);
    block
        .labels
        .push(hcl::BlockLabel::String("filter".to_string()));
    block
}

/// Machine types the stack's capacity groups name, by pool. Names that could not be a machine
/// type are left out rather than written into the module.
///
/// A pool the module's settings list without a machine is automatic: preparing this module put
/// a machine in its capacity group, but registration picks the one the install runs, which can be
/// bigger.
fn declared_machines(ctx: &EmitContext<'_>) -> std::collections::BTreeMap<String, String> {
    let plain = |value: &str| {
        !value.is_empty()
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    };
    ctx.stack
        .resources()
        .filter_map(|(_, entry)| entry.config.downcast_ref::<ComputeCluster>())
        .flat_map(|cluster| &cluster.capacity_groups)
        .filter(|group| {
            ctx.stack_settings
                .compute
                .as_ref()
                .and_then(|compute| compute.pools.get(&group.group_id))
                .is_none_or(|selection| selection.machine().is_some())
        })
        .filter_map(|group| {
            let machine = group.instance_type.as_deref()?;
            (plain(&group.group_id) && plain(machine))
                .then(|| (group.group_id.clone(), machine.to_string()))
        })
        .collect()
}

pub(crate) fn gateway_subnet_ids(ctx: &EmitContext<'_>) -> Result<Expression> {
    let network =
        alien_core::sandbox_egress::sandbox_egress_network(ctx.stack).map_err(|error| {
            AlienError::new(ErrorData::OperationNotSupported {
                operation: "sandbox gateway subnets".to_string(),
                reason: error.to_string(),
            })
        })?;
    let label = ctx
        .name_for(network.id)
        .expect("network has a generated name");
    Ok(match network.vpc {
        alien_core::sandbox_egress::SandboxEgressVpc::Created => expr::raw(format!("var.network_mode == \"create-new\" ? aws_subnet.{label}_sandbox_gateway[*].id : var.sandbox_gateway_subnet_ids")),
        alien_core::sandbox_egress::SandboxEgressVpc::BroughtByCustomer => expr::raw("var.sandbox_gateway_subnet_ids"),
    })
}

fn has_sandboxes(ctx: &EmitContext<'_>) -> bool {
    !ctx.targets_kubernetes
        && ctx
            .stack
            .resources()
            .find(|(_, entry)| entry.config.downcast_ref::<Network>().is_some())
            .is_some_and(|(id, _)| id == ctx.resource_id)
        && ctx.stack.resources().any(|(_, entry)| {
            entry
                .config
                .downcast_ref::<Sandbox>()
                .is_some_and(|sandbox| {
                    matches!(sandbox.egress, alien_core::SandboxEgress::Internet)
                })
        })
}

fn needs_gateway(ctx: &EmitContext<'_>) -> bool {
    alien_core::sandbox_egress::has_sandbox_gateway(ctx.stack)
}

pub(crate) fn sandbox_subnet_ids(ctx: &EmitContext<'_>) -> Result<Expression> {
    let network =
        alien_core::sandbox_egress::sandbox_egress_network(ctx.stack).map_err(|error| {
            AlienError::new(ErrorData::OperationNotSupported {
                operation: "sandbox connector subnets".into(),
                reason: error.to_string(),
            })
        })?;
    let label = ctx.name_for(network.id).ok_or_else(|| {
        AlienError::new(ErrorData::GenericError {
            message: format!("network '{}' has no generated name", network.id),
        })
    })?;
    Ok(match network.vpc {
        alien_core::sandbox_egress::SandboxEgressVpc::Created => expr::raw(format!("var.network_mode == \"create-new\" ? aws_subnet.{label}_sandbox[*].id : var.sandbox_subnet_ids")),
        alien_core::sandbox_egress::SandboxEgressVpc::BroughtByCustomer => expr::raw("var.sandbox_subnet_ids"),
    })
}

fn network_validation(ctx: &EmitContext<'_>, label: &str) -> Result<TfFragment> {
    let mut fragment = TfFragment::default();
    fragment.data_blocks.push(crate::block::data_block(
        "aws_vpc",
        &format!("{label}_sandbox_vpc"),
        [attr("id", vpc_id_expr(ctx))],
    ));
    let main = format!("{label}_sandbox_main");
    fragment.data_blocks.push(crate::block::data_block(
        "aws_route_table",
        &main,
        [
            attr("vpc_id", vpc_id_expr(ctx)),
            nested_block(
                "filter",
                vec![
                    attr("name", Expression::from("association.main")),
                    attr("values", Expression::from(vec![Expression::from("true")])),
                ],
            ),
        ],
    ));
    let mut scopes = vec![("sandbox", sandbox_subnet_ids(ctx)?)];
    if needs_gateway(ctx) {
        scopes.extend([
            ("sandbox_gateway", gateway_subnet_ids(ctx)?),
            ("private", private_subnet_ids_expr(ctx)),
        ]);
    }
    let created = ctx
        .resource
        .config
        .downcast_ref::<Network>()
        .is_some_and(|network| matches!(network.settings, NetworkSettings::Create { .. }));
    for (kind, ids) in scopes {
        let name = format!("{label}_{kind}");
        let expression = hcl::format::to_string(&ids).expect("expression serializes");
        let count = || attr("count", expr::raw(format!("length({expression})")));
        let mut subnet_attributes = vec![
            count(),
            attr("id", expr::raw(format!("({expression})[count.index]"))),
        ];
        subnet_attributes.push(nested_block("lifecycle",vec![nested_block("postcondition",vec![
            attr("condition",expr::raw(format!("self.vpc_id == ({})",hcl::format::to_string(&vpc_id_expr(ctx)).expect("expression serializes")))),
            attr("error_message",Expression::from("Sandbox, gateway, and workload subnets must belong to the deployment VPC.")),
        ])]));
        fragment.data_blocks.push(crate::block::data_block(
            "aws_subnet",
            &name,
            subnet_attributes,
        ));
        let mut table_ids = vec![
            count(),
            attr("vpc_id", vpc_id_expr(ctx)),
            nested_block(
                "filter",
                vec![
                    attr("name", Expression::from("association.subnet-id")),
                    attr(
                        "values",
                        expr::raw(format!("[({expression})[count.index]]")),
                    ),
                ],
            ),
        ];
        if created {
            let mut dependencies = vec![expr::traversal(["aws_route_table_association", &name])];
            if kind == "sandbox_gateway" {
                dependencies.push(expr::traversal([
                    "aws_route",
                    &format!("{label}_sandbox_gateway_nat"),
                ]));
            }
            table_ids.push(attr("depends_on", Expression::from(dependencies)));
        }
        fragment.data_blocks.push(crate::block::data_block(
            "aws_route_tables",
            &name,
            table_ids,
        ));
        let (condition, error_message) = match kind {
            "sandbox" => (
                "alltrue([for route in self.routes : route.gateway_id == \"local\"])",
                "Sandbox connector subnets must have only local VPC routes.",
            ),
            // Gateway tasks inherit the compute nodes' workload-subnet routes. Checking only
            // the load balancer subnets would still admit S3/DynamoDB gateway endpoint routes.
            _ => (
                "length([for route in self.routes : route if route.cidr_block == \"0.0.0.0/0\" && route.nat_gateway_id != \"\"]) == 1 && alltrue([for route in self.routes : route.gateway_id == \"local\" || (route.cidr_block == \"0.0.0.0/0\" && route.nat_gateway_id != \"\")])",
                "Gateway and workload subnets must have only local VPC routes and the NAT default route; VPC endpoint routes are not supported.",
            ),
        };
        fragment.data_blocks.push(crate::block::data_block(
            "aws_route_table",
            &name,
            [
                count(),
                attr("route_table_id", expr::raw(format!("coalesce(one(data.aws_route_tables.{name}[count.index].ids),data.aws_route_table.{main}.id)"))),
                nested_block("lifecycle", vec![nested_block("postcondition", vec![
                    attr("condition", expr::raw(condition)),
                    attr("error_message", Expression::from(error_message)),
                ])]),
            ],
        ));
    }
    let mut conditions=vec![
        (format!("length(distinct(data.aws_subnet.{label}_sandbox[*].availability_zone_id)) >= 2"),"Sandbox subnets must span at least two availability zones."),
        (format!("alltrue([for subnet in data.aws_subnet.{label}_sandbox : subnet.ipv6_cidr_block == \"\"] )"),"Sandbox connector subnets must not have IPv6 CIDRs."),
    ];
    if needs_gateway(ctx) {
        // aws_route_table omits endpoint, propagated, and some service-ENI routes,
        // and does not expose route state. Ask EC2 to filter the original tables so
        // those routes cannot disappear from the validation view.
        for (suffix, filter, value) in [
            ("endpoint", "route.gateway-id", "vpce-*"),
            ("propagated", "route.origin", "EnableVgwRoutePropagation"),
            ("eni", "route.network-interface-id", "*"),
            ("blackhole", "route.state", "blackhole"),
        ] {
            let name = format!("{label}_sandbox_unsafe_{suffix}");
            fragment.data_blocks.push(crate::block::data_block(
                "aws_route_tables",
                &name,
                [
                    attr("vpc_id", vpc_id_expr(ctx)),
                    nested_block(
                        "filter",
                        vec![
                            attr("name", Expression::from(filter)),
                            attr("values", Expression::from(vec![Expression::from(value)])),
                        ],
                    ),
                ],
            ));
            conditions.push((
                format!("length(setintersection(toset(data.aws_route_tables.{name}.ids), toset(concat(data.aws_route_table.{label}_sandbox[*].id, data.aws_route_table.{label}_sandbox_gateway[*].id, data.aws_route_table.{label}_private[*].id)))) == 0"),
                "Sandbox, gateway, and workload subnets must not have VPC endpoint, propagated, network-interface, or blackhole routes.",
            ));
        }
        conditions.extend([
        (format!("length(distinct(data.aws_subnet.{label}_sandbox_gateway[*].availability_zone_id)) >= 2"),"Gateway subnets must span at least two availability zones."),
        (format!("length(setintersection(toset(data.aws_subnet.{label}_sandbox[*].id),toset(concat(data.aws_subnet.{label}_sandbox_gateway[*].id,data.aws_subnet.{label}_private[*].id)))) == 0 && length(setintersection(toset(data.aws_subnet.{label}_sandbox_gateway[*].id),toset(data.aws_subnet.{label}_private[*].id))) == 0"),"Sandbox and gateway subnets must be dedicated."),
        (format!("length(distinct(flatten([for table in concat(data.aws_route_table.{label}_sandbox_gateway,data.aws_route_table.{label}_private) : [for route in table.routes : route.nat_gateway_id if route.cidr_block == \"0.0.0.0/0\"]]))) == 1"),"Gateway and workloads must share the deployment NAT gateway."),
    ]);
    }
    fragment.resource_blocks.push(resource_block(
        "terraform_data",
        &format!("{label}_sandbox_network_validation"),
        [
            attr(
                "input",
                expr::raw(format!("data.aws_route_table.{label}_sandbox[*].id")),
            ),
            nested_block(
                "lifecycle",
                conditions
                    .into_iter()
                    .map(|(condition, message)| {
                        nested_block(
                            "precondition",
                            vec![
                                attr("condition", expr::raw(condition)),
                                attr("error_message", Expression::from(message)),
                            ],
                        )
                    })
                    .collect(),
            ),
        ],
    ));
    Ok(fragment)
}
