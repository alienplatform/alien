//! What the registration receives when an install overrides part of the package's settings.
//!
//! An install keeps its overlay across releases, so a release can add a pool the overlay has
//! never heard of. These tests plan the generated module and read the settings it registers.

use super::helpers::{assert_terraform_valid, linter_files, render, test_utils};
use alien_core::{
    ComputePoolSelection, ComputeSettings, ContainerResourceSelection, Stack, StackSettings,
};
use alien_terraform::TerraformTarget;

fn fixed(machines: u32, machine: &str) -> ComputePoolSelection {
    ComputePoolSelection::Fixed {
        machines,
        machine: Some(machine.to_string()),
        failure_domains: None,
        data_disk_gib: None,
    }
}

fn memory(size: &str) -> ContainerResourceSelection {
    ContainerResourceSelection {
        memory: Some(size.to_string()),
        ..Default::default()
    }
}

const RUNS: &str = r#"
run "empty_overlay_keeps_every_default" {
  command = plan
  assert {
    condition     = local.deployment_settings.compute == jsondecode(var.advanced_settings_json).compute
    error_message = "An empty overlay must keep the generated compute."
  }
}
run "overlay_for_one_pool_keeps_the_other_pool" {
  command = plan
  variables {
    advanced_settings_overlay_json = jsonencode({ compute = { pools = { general = { mode = "autoscale", min = 1, max = 3 } } } })
  }
  assert {
    condition     = local.deployment_settings.compute.pools.telemetry == jsondecode(var.advanced_settings_json).compute.pools.telemetry
    error_message = "A pool the overlay does not name must keep its default."
  }
  assert {
    condition     = jsonencode(local.deployment_settings.compute.pools.general) == jsonencode({ mode = "autoscale", min = 1, max = 3 })
    error_message = "The overlay's pool must win whole, without the default's fields."
  }
  assert {
    condition     = local.deployment_settings.compute.containers == jsondecode(var.advanced_settings_json).compute.containers
    error_message = "Containers the overlay does not name must keep their defaults."
  }
}
run "overlay_for_one_container_keeps_the_rest" {
  command = plan
  variables {
    advanced_settings_overlay_json = jsonencode({ compute = { containers = { api = { memory = "4Gi" } } } })
  }
  assert {
    condition     = jsonencode(local.deployment_settings.compute.containers) == jsonencode({ api = { memory = "4Gi" }, collector = { memory = "2Gi" } })
    error_message = "Only the overlay's container may change."
  }
  assert {
    condition     = local.deployment_settings.compute.pools == jsondecode(var.advanced_settings_json).compute.pools
    error_message = "Pools must keep their defaults."
  }
}
run "overlay_adds_compute_to_settings_without_any" {
  command = plan
  variables {
    advanced_settings_json         = "{}"
    advanced_settings_overlay_json = jsonencode({ compute = { pools = { general = { mode = "fixed", machines = 2 } } } })
  }
  assert {
    condition     = jsonencode(local.deployment_settings.compute) == jsonencode({ pools = { general = { mode = "fixed", machines = 2 } } })
    error_message = "The overlay's compute must be registered as written."
  }
}
run "null_compute_clears_the_defaults" {
  command = plan
  variables {
    advanced_settings_overlay_json = jsonencode({ compute = null })
  }
  assert {
    condition     = local.deployment_settings.compute == null
    error_message = "A null compute is how an overlay drops the generated compute."
  }
}
run "no_compute_on_either_side_registers_none" {
  command = plan
  variables {
    advanced_settings_json = "{}"
  }
  assert {
    condition     = !can(local.deployment_settings.compute)
    error_message = "The merge must not add compute of its own."
  }
}
"#;

fn assert_overlay_merges_per_entry(target: TerraformTarget, provider: &str, variables: &str) {
    let module = render(
        &Stack::new("overlay".to_string()).build(),
        target,
        StackSettings {
            compute: Some(ComputeSettings {
                pools: [
                    ("general".to_string(), fixed(1, "general-machine")),
                    ("telemetry".to_string(), fixed(2, "telemetry-machine")),
                ]
                .into(),
                containers: [
                    ("api".to_string(), memory("1Gi")),
                    ("collector".to_string(), memory("2Gi")),
                ]
                .into(),
            }),
            ..StackSettings::default()
        },
    );
    assert_terraform_valid(&module, "advanced settings overlay");
    let mut files = linter_files(&module);
    files.insert(
        "overlay.tftest.hcl".to_string(),
        format!(
            "mock_provider \"{provider}\" {{}}\nmock_provider \"random\" {{}}\n\
             variables {{\n  name = \"overlay\"\n  token = \"test\"\n{variables}}}\n{RUNS}"
        ),
    );
    test_utils::terraform_test(&files).assert_ok(format!("{provider} settings overlay"));
}

#[test]
fn aws_overlay_keeps_the_compute_it_does_not_name() {
    assert_overlay_merges_per_entry(TerraformTarget::Aws, "aws", "");
}

#[test]
fn gcp_overlay_keeps_the_compute_it_does_not_name() {
    assert_overlay_merges_per_entry(
        TerraformTarget::Gcp,
        "google",
        "  gcp_project = \"example\"\n  gcp_region = \"us-central1\"\n",
    );
}

#[test]
fn azure_overlay_keeps_the_compute_it_does_not_name() {
    assert_overlay_merges_per_entry(
        TerraformTarget::Azure,
        "azurerm",
        "  azure_subscription_id = \"00000000-0000-0000-0000-000000000000\"\n  azure_resource_group_name = \"example-rg\"\n",
    );
}
