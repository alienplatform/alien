//! AWS created network: which availability zones new subnets use, and that subnets which exist
//! never move.
//!
//! In eu-north-1, `m8id.2xlarge` is offered in zones a and c, not b. The mocked offerings below
//! say the same, and `m7i.large` is offered in all three.

use super::helpers::{assert_terraform_valid, linter_files, test_utils};
use alien_core::{
    import::EmitContext, CapacityGroup, ComputeCluster, ComputePoolSelection, ComputeSettings,
    Network, NetworkSettings, Platform, ResourceLifecycle, Result, Stack, StackSettings,
};
use alien_terraform::{
    block::{attr, resource_block},
    emitters::aws::helpers::{private_subnet_ids_expr, required_label, vpc_id_expr},
    expr, generate_terraform_module, ModuleFiles, TerraformOptions, TerraformTarget, TfEmitter,
    TfFragment, TfRegistry,
};
use hcl::expr::Expression;

/// A minimal compute-cluster emitter: a load balancer in the network's private subnets, so a plan
/// shows what moving those subnets would replace.
struct ComputeStandIn;

impl TfEmitter for ComputeStandIn {
    fn emit(&self, ctx: &EmitContext<'_>) -> Result<TfFragment> {
        let label = required_label(ctx)?;
        Ok(TfFragment::default()
            .with_resource(resource_block(
                "aws_security_group",
                label,
                [attr("vpc_id", vpc_id_expr(ctx))],
            ))
            .with_resource(resource_block(
                "aws_lb",
                label,
                [
                    attr("internal", Expression::Bool(true)),
                    attr("subnets", private_subnet_ids_expr(ctx)),
                ],
            )))
    }

    fn emit_import_ref(&self, ctx: &EmitContext<'_>) -> Result<Expression> {
        let label = required_label(ctx)?;
        Ok(expr::object([(
            "securityGroupId",
            expr::traversal(["aws_security_group", label, "id"]),
        )]))
    }
}

/// A created network and one compute pool. `declared` is the machine the stack's capacity group
/// names; `selected` the one the deployment settings name.
fn module(declared: Option<&str>, selected: Option<&str>) -> ModuleFiles {
    let network = NetworkSettings::Create {
        cidr: None,
        availability_zones: 2,
    };
    let stack = Stack::new("zones".to_string())
        .add(
            Network::new("default-network".to_string())
                .settings(network.clone())
                .build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            ComputeCluster::new("compute".to_string())
                .capacity_group(CapacityGroup {
                    group_id: "general".to_string(),
                    instance_type: declared.map(str::to_string),
                    profile: None,
                    min_size: 2,
                    max_size: 2,
                    scale_policy: None,
                    nested_virtualization: None,
                    data_disk_gib_range: None,
                })
                .build(),
            ResourceLifecycle::Live,
        )
        .build();
    let mut registry = TfRegistry::built_in();
    registry.register(ComputeCluster::RESOURCE_TYPE, Platform::Aws, ComputeStandIn);
    let compute = selected.map(|machine| ComputeSettings {
        pools: [(
            "general".to_string(),
            ComputePoolSelection::Fixed {
                machines: 2,
                machine: Some(machine.to_string()),
                failure_domains: None,
                data_disk_gib: None,
            },
        )]
        .into(),
        containers: Default::default(),
    });
    render(
        &stack,
        &registry,
        StackSettings {
            network: Some(network),
            compute,
            ..StackSettings::default()
        },
    )
}

fn render(stack: &Stack, registry: &TfRegistry, stack_settings: StackSettings) -> ModuleFiles {
    generate_terraform_module(
        stack,
        TerraformTarget::Aws,
        TerraformOptions {
            setup_identity: None,
            pins: alien_core::SetupPins::compiled_in(),
            display_name: None,
            registry,
            stack_settings,
            registration: None,
            helm_install: None,
            supported_aws_regions: Vec::new(),
        },
    )
    .expect("module should render")
}

const MOCKS: &str = r#"
mock_provider "aws" {
  mock_data "aws_availability_zones" {
    defaults = {
      names    = ["eu-north-1a", "eu-north-1b", "eu-north-1c"]
      zone_ids = ["eun1-az1", "eun1-az2", "eun1-az3"]
    }
  }
  mock_data "aws_ec2_instance_type_offerings" {
    defaults = {
      locations      = ["eu-north-1a", "eu-north-1c", "eu-north-1a", "eu-north-1b", "eu-north-1c"]
      instance_types = ["m8id.2xlarge", "m8id.2xlarge", "m7i.large", "m7i.large", "m7i.large"]
    }
  }
  mock_data "aws_region" { defaults = { region = "eu-north-1", name = "eu-north-1" } }
  mock_data "aws_caller_identity" { defaults = { account_id = "123456789012" } }
  mock_resource "aws_iam_policy" { defaults = { arn = "arn:aws:iam::123456789012:policy/mock" } }
  mock_resource "aws_iam_role" { defaults = { arn = "arn:aws:iam::123456789012:role/mock" } }
  mock_resource "aws_cloudwatch_log_group" { defaults = { arn = "arn:aws:logs:eu-north-1:123456789012:log-group:mock" } }
  mock_resource "aws_kms_key" { defaults = { arn = "arn:aws:kms:eu-north-1:123456789012:key/mock" } }
}
mock_provider "random" {}
variables {
  name         = "zones"
  aws_region   = "eu-north-1"
  network_mode = "create-new"
}
"#;

fn terraform_test(module: &ModuleFiles, runs: &str) -> test_utils::LinterRun {
    let mut files = linter_files(module);
    files.insert("zones.tftest.hcl".to_string(), format!("{MOCKS}{runs}"));
    test_utils::terraform_test(&files)
}

/// `run` blocks asserting the zones of the created subnets.
fn zones_run(name: &str, variables: &str, zones: &[&str]) -> String {
    let list = zones
        .iter()
        .map(|zone| format!("\"{zone}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"
run "{name}" {{
  command = plan
  variables {{
{variables}
  }}
  assert {{
    condition     = aws_subnet.default_network_private[*].availability_zone == [{list}]
    error_message = "private subnet zones: ${{jsonencode(aws_subnet.default_network_private[*].availability_zone)}}"
  }}
  assert {{
    condition     = aws_subnet.default_network_public[*].availability_zone == [{list}]
    error_message = "public subnet zones: ${{jsonencode(aws_subnet.default_network_public[*].availability_zone)}}"
  }}
}}
"#
    )
}

#[test]
fn a_new_install_uses_only_zones_that_offer_the_selected_machine() {
    // The machine is in the settings the module was generated with.
    let module = module(None, Some("m8id.2xlarge"));
    assert_terraform_valid(&module, "zones from settings");
    let runs = [
        zones_run(
            "flag_selects_zones_offering_the_machine",
            "select_zones_for_machines = true",
            &["eu-north-1a", "eu-north-1c"],
        ),
        zones_run(
            "without_flag_the_first_zones_as_before",
            "select_zones_for_machines = false",
            &["eu-north-1a", "eu-north-1b"],
        ),
        zones_run(
            "machine_changed_in_the_settings_overlay",
            r#"select_zones_for_machines = true
    advanced_settings_overlay_json = "{\"compute\":{\"pools\":{\"general\":{\"mode\":\"fixed\",\"machines\":2,\"machine\":\"m7i.large\"}}}}""#,
            &["eu-north-1a", "eu-north-1b"],
        ),
        zones_run(
            "pool_whose_machine_is_chosen_at_deploy_time",
            r#"select_zones_for_machines = true
    advanced_settings_overlay_json = "{\"compute\":{\"pools\":{\"general\":{\"mode\":\"fixed\",\"machines\":2}}}}""#,
            &["eu-north-1a", "eu-north-1b"],
        ),
    ]
    .concat();
    terraform_test(&module, &runs).assert_ok("zones from settings terraform test");
}

#[test]
fn a_machine_from_the_stack_defaults_constrains_zones_and_the_settings_win() {
    let module = module(Some("m8id.2xlarge"), None);
    let runs = [
        zones_run(
            "declared_machine",
            "select_zones_for_machines = true",
            &["eu-north-1a", "eu-north-1c"],
        ),
        zones_run(
            "settings_override_the_declared_machine",
            r#"select_zones_for_machines = true
    advanced_settings_overlay_json = "{\"compute\":{\"pools\":{\"general\":{\"mode\":\"fixed\",\"machines\":2,\"machine\":\"m7i.large\"}}}}""#,
            &["eu-north-1a", "eu-north-1b"],
        ),
    ]
    .concat();
    terraform_test(&module, &runs).assert_ok("declared machine terraform test");
}

#[test]
fn too_few_zones_for_the_machine_fail_the_plan_naming_machine_and_zones() {
    let module = module(None, Some("m8id.2xlarge"));
    let run = terraform_test(
        &module,
        r#"
run "three_zones_requested" {
  command = plan
  variables {
    select_zones_for_machines = true
    availability_zones        = 3
  }
}
"#,
    );
    let output = format!("{}\n{}", run.stdout, run.stderr);
    let output = output.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        matches!(run.status, test_utils::LinterStatus::Failed(_)),
        "plan should fail: {output}"
    );
    for expected in [
        "availability_zones is 3, but only 2 zones offer every selected machine type: [eu-north-1a, eu-north-1c].",
        "m8id.2xlarge is offered in [eu-north-1a, eu-north-1c].",
    ] {
        assert!(output.contains(expected), "missing {expected:?} in: {output}");
    }
}

/// Subnets that exist keep their zone and range whatever the zone choice says now; only a subnet
/// added later follows it.
#[test]
fn existing_subnets_never_move_and_a_repeated_zone_is_refused() {
    let module = module(None, Some("m8id.2xlarge"));
    let runs = r#"
run "installed_before_zones_followed_machines" {
  variables {
    select_zones_for_machines = false
  }
}

run "flag_set_later_moves_nothing" {
  command = plan
  variables {
    select_zones_for_machines = true
  }
  assert {
    condition     = aws_subnet.default_network_private[*].availability_zone == ["eu-north-1a", "eu-north-1b"]
    error_message = "existing subnets moved"
  }
}
"#;
    terraform_test(&module, runs).assert_ok("existing subnets terraform test");

    let runs = r#"
run "installed_in_three_zones" {
  variables {
    availability_zones = 3
  }
}

run "flag_set_later_still_needs_enough_zones" {
  command = plan
  variables {
    select_zones_for_machines = true
    availability_zones        = 3
  }
  expect_failures = [aws_vpc.default_network]
}
"#;
    terraform_test(&module, runs).assert_ok("too few zones on an existing install");

    let runs = r#"
run "installed_in_a_and_c" {
  variables {
    select_zones_for_machines = true
  }
}

run "offering_added_in_b_then_a_third_zone" {
  command = plan
  override_data {
    target = data.aws_ec2_instance_type_offerings.default_network_zones
    values = {
      locations      = ["eu-north-1a", "eu-north-1b", "eu-north-1c"]
      instance_types = ["m8id.2xlarge", "m8id.2xlarge", "m8id.2xlarge"]
    }
  }
  variables {
    select_zones_for_machines = true
    availability_zones        = 3
  }
  expect_failures = [aws_route_table.default_network_private]
}
"#;
    terraform_test(&module, runs).assert_ok("repeated zone terraform test");
}

/// Older modules gave public subnets ranges `0..zones` and private ones `zones..2 * zones`, and the
/// sandbox subnets take 6 to 11. An install can hold any of those when a subnet is created: on a
/// retry of a first apply that stopped halfway, for a replaced subnet, or for an added zone.
#[test]
fn new_subnets_never_ask_for_a_range_an_existing_install_can_hold() {
    let module = module(None, None);
    let runs = [1, 2, 3]
        .map(|zones| {
            format!(
                r#"
run "zones_{zones}" {{
  command = plan
  variables {{
    availability_zones = {zones}
  }}
  assert {{
    condition = length(setintersection(
      concat(aws_subnet.default_network_public[*].cidr_block, aws_subnet.default_network_private[*].cidr_block),
      [for index in range(12) : cidrsubnet("10.42.0.0/16", 8, index)]
    )) == 0
    error_message = "held: ${{jsonencode(concat(aws_subnet.default_network_public[*].cidr_block, aws_subnet.default_network_private[*].cidr_block))}}"
  }}
  assert {{
    condition     = length(distinct(concat(aws_subnet.default_network_public[*].cidr_block, aws_subnet.default_network_private[*].cidr_block))) == 2 * {zones}
    error_message = "two subnets share a range"
  }}
}}
"#
            )
        })
        .concat();
    terraform_test(&module, &runs).assert_ok("subnet ranges terraform test");
}

/// A named machine limits the zones to those that offer it. An automatic pool's machine is picked
/// at registration and can be bigger than the one preparing the module put in its capacity group,
/// so that one adds no constraint.
#[test]
fn only_named_machines_choose_the_zones() {
    // The template's settings name the machine, as they do for one the release declares.
    let named = module(Some("m8id.2xlarge"), Some("m8id.2xlarge"));
    let locals = |module: &ModuleFiles| module.get("locals.tf").unwrap().to_string();
    assert!(locals(&named).contains("m8id.2xlarge"));
    let automatic = {
        let network = NetworkSettings::Create {
            cidr: None,
            availability_zones: 2,
        };
        let stack = Stack::new("zones".to_string())
            .add(
                Network::new("default-network".to_string())
                    .settings(network.clone())
                    .build(),
                ResourceLifecycle::Frozen,
            )
            .add(
                ComputeCluster::new("compute".to_string())
                    .capacity_group(CapacityGroup {
                        group_id: "general".to_string(),
                        instance_type: Some("m8id.2xlarge".to_string()),
                        profile: None,
                        min_size: 2,
                        max_size: 2,
                        scale_policy: None,
                        nested_virtualization: None,
                        data_disk_gib_range: None,
                    })
                    .build(),
                ResourceLifecycle::Live,
            )
            .build();
        let mut registry = TfRegistry::built_in();
        registry.register(ComputeCluster::RESOURCE_TYPE, Platform::Aws, ComputeStandIn);
        render(
            &stack,
            &registry,
            StackSettings {
                network: Some(network),
                compute: Some(ComputeSettings {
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
                    containers: Default::default(),
                }),
                ..StackSettings::default()
            },
        )
    };
    assert!(!locals(&automatic).contains("m8id.2xlarge"));
    for (module, zones) in [
        (&named, ["eu-north-1a", "eu-north-1c"]),
        (&automatic, ["eu-north-1a", "eu-north-1b"]),
    ] {
        let runs = zones_run("zones", "select_zones_for_machines = true", &zones);
        terraform_test(module, &runs).assert_ok("named machines terraform test");
    }
}

/// Without machines there is nothing to choose zones for, so the module must not read the region's
/// instance types (a permission the install would need for nothing) or offer the choice.
#[test]
fn a_network_without_compute_neither_reads_offerings_nor_offers_the_zone_choice() {
    let network = NetworkSettings::Create {
        cidr: None,
        availability_zones: 2,
    };
    let stack = Stack::new("zones".to_string())
        .add(
            Network::new("default-network".to_string())
                .settings(network.clone())
                .build(),
            ResourceLifecycle::Frozen,
        )
        .build();
    let module = render(
        &stack,
        &TfRegistry::built_in(),
        StackSettings {
            network: Some(network),
            ..StackSettings::default()
        },
    );
    for (path, contents) in module.iter() {
        for absent in [
            "aws_ec2_instance_type_offerings",
            "DescribeInstanceTypeOfferings",
            "select_zones_for_machines",
        ] {
            assert!(!contents.contains(absent), "{path} contains {absent}");
        }
    }
    let runs = zones_run(
        "the_first_zones",
        "availability_zones = 2",
        &["eu-north-1a", "eu-north-1b"],
    );
    terraform_test(&module, &runs).assert_ok("network without compute terraform test");
}

#[test]
fn the_readme_lists_the_zone_choice_and_the_permission_it_needs() {
    let module = module(None, Some("m8id.2xlarge"));
    let readme = module.get("README.md").expect("README should render");
    let line = readme
        .lines()
        .find(|line| line.starts_with("- `select_zones_for_machines`:"))
        .expect("README should list the variable");
    assert!(
        line.contains("`ec2:DescribeInstanceTypeOfferings`"),
        "{line}"
    );
}

/// The rendered subnets ignore zone and range changes: without that, any change to the zone
/// choice or the count replaces subnets an existing install runs in.
#[test]
fn created_subnets_ignore_zone_and_range_changes() {
    let module = module(None, Some("m8id.2xlarge"));
    let network = module
        .get("default_network.tf")
        .expect("network file should render");
    let normalized = network.split_whitespace().collect::<Vec<_>>().join(" ");
    let normalized = normalized.replace("[ ", "[").replace(" ]", "]");
    for subnet in ["default_network_public", "default_network_private"] {
        let start = normalized
            .find(&format!("resource \"aws_subnet\" \"{subnet}\""))
            .expect("subnet should render");
        let body = &normalized[start..];
        let body = &body[..body[1..]
            .find("resource \"")
            .map_or(body.len(), |end| end + 1)];
        assert!(
            body.contains("ignore_changes = [availability_zone, cidr_block]"),
            "{subnet} must keep its zone and range: {body}"
        );
    }
}
