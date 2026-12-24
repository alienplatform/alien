//! Platform actions on an existing deployment: compute, environment variables,
//! stack inputs, health checks, machines, and machine join tokens.

use std::collections::HashMap;
use std::io::IsTerminal;
use std::str::FromStr;
use std::time::Duration;

use alien_core::{
    environment_variable_applies, ComputePoolSelection, ComputeSettings, Platform, StackInputKind,
    StackState,
};
use alien_error::{AlienError, Context, IntoAlienError};
use alien_manager_api::types::ValueKind;
use alien_platform_api::types::{
    DeploymentDetailResponse, DrainMachinesMachineRequest, EnvironmentVariableConfig,
    UpdateDeploymentComputeRequest, UpdateDeploymentEnvironmentVariablesRequest,
};
use alien_platform_api::SdkResultExt as _;
use serde_json::{Map, Value};

use crate::commands::value_access::{
    self, platform_json, store_deployment_values, StoredValues, ValueWrite,
};
use crate::error::{ErrorData, Result};
use crate::interaction::ConfirmationMode;
use crate::output::{print_json, prompt_confirm};
use crate::ui::{command, dim_label, make_table, print_table, success_line};

/// A requested change to one machine pool. Unset fields keep the pool's current value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PoolChange {
    pub pool: Option<String>,
    pub machines: Option<u32>,
    pub min: Option<u32>,
    pub max: Option<u32>,
    pub machine: Option<String>,
    /// Data disk size per machine in GiB; 0 runs the pool without one.
    pub data_disk_gib: Option<u32>,
}

impl PoolChange {
    fn is_empty(&self) -> bool {
        self.machines.is_none()
            && self.min.is_none()
            && self.max.is_none()
            && self.machine.is_none()
            && self.data_disk_gib.is_none()
    }
}

/// Parses `--data-disk`: whole GiB as a number or with a `Gi`/`Ti` suffix,
/// such as `50`, `50Gi` or `1Ti`. `0` runs the pool without a data disk.
pub(crate) fn parse_data_disk_gib(value: &str) -> std::result::Result<u32, String> {
    let invalid = || format!("'{value}' is not a whole number of GiB, such as 50Gi, 1Ti or 0");
    let (number, multiplier) = match value.strip_suffix("Ti") {
        Some(number) => (number, 1024),
        None => (value.strip_suffix("Gi").unwrap_or(value), 1),
    };
    number
        .parse::<u32>()
        .ok()
        .and_then(|number| number.checked_mul(multiplier))
        .ok_or_else(invalid)
}

fn describe_data_disk(size_gib: Option<u32>) -> String {
    match size_gib {
        None => "the release default".to_string(),
        Some(0) => "no data disk".to_string(),
        Some(size_gib) => format!("{size_gib} GiB"),
    }
}

/// Compute changes for `alien deployments set-compute`.
#[derive(Debug, Clone, Default)]
pub(crate) struct ComputeChange {
    pub pool: PoolChange,
    /// `None` keeps the saved overrides; `Some` replaces them (empty clears them).
    pub quota_warning_overrides: Option<Vec<String>>,
}

fn detail_json(deployment: &DeploymentDetailResponse) -> Result<Value> {
    serde_json::to_value(deployment)
        .into_alien_error()
        .context(ErrorData::JsonError {
            operation: "serialize".to_string(),
            reason: "deployment detail".to_string(),
        })
}

fn request_body<T: serde::de::DeserializeOwned>(value: Value, field: &str) -> Result<T> {
    serde_json::from_value(value)
        .into_alien_error()
        .context(ErrorData::ValidationError {
            field: field.to_string(),
            message: "The request doesn't match the Platform API schema".to_string(),
        })
}

// ---------------------------------------------------------------------------
// Compute
// ---------------------------------------------------------------------------

fn pool_list(compute: &ComputeSettings) -> String {
    let mut ids: Vec<&str> = compute.pools.keys().map(String::as_str).collect();
    ids.sort_unstable();
    ids.join(", ")
}

fn select_pool(compute: &ComputeSettings, requested: Option<&str>) -> Result<String> {
    let invalid = |message: String| {
        AlienError::new(ErrorData::ValidationError {
            field: "pool".to_string(),
            message,
        })
    };
    if let Some(pool) = requested {
        return Ok(pool.to_string());
    }
    match compute.pools.len() {
        0 => Err(invalid(
            "This deployment has no stored compute pool choices. Choose compute pools \
             during deployment setup; rerunning `alien deploy` alone doesn't save them."
                .to_string(),
        )),
        1 => Ok(compute.pools.keys().next().expect("one pool").clone()),
        _ => Err(invalid(format!(
            "This deployment has several machine pools ({}). Pass --pool.",
            pool_list(compute)
        ))),
    }
}

/// What `change` starts from for a pool the deployment has no saved choice for. The pool can
/// still be installed, so a change that says its full size is sent and the API decides.
fn unsaved_pool_selection(
    compute: &ComputeSettings,
    pool: &str,
    change: &PoolChange,
) -> Result<ComputePoolSelection> {
    match (change.machines, change.min, change.max) {
        (Some(machines), _, _) => Ok(ComputePoolSelection::Fixed {
            machines,
            machine: None,
            failure_domains: None,
            data_disk_gib: None,
        }),
        (None, Some(min), Some(max)) => Ok(ComputePoolSelection::Autoscale {
            min,
            max,
            machine: None,
            failure_domains: None,
            data_disk_gib: None,
        }),
        _ => Err(AlienError::new(ErrorData::ValidationError {
            field: "pool".to_string(),
            message: format!(
                "Pool '{pool}' has no saved compute choice. Saved pools: {}. To set it, pass \
                 --machines, or both --min and --max.",
                pool_list(compute)
            ),
        })),
    }
}

/// Applies `change` to one pool of `current` and returns the selected pool and
/// the full compute settings to send.
///
/// A compute update replaces the whole pool map, so every other pool is sent
/// back unchanged. The pool's failure-domain placement is kept: it is fixed
/// once machines exist.
pub(crate) fn apply_pool_change(
    current: Option<&ComputeSettings>,
    change: &PoolChange,
) -> Result<(String, ComputeSettings)> {
    let mut compute = current.cloned().unwrap_or_default();
    let pool_id = select_pool(&compute, change.pool.as_deref())?;
    let selection = match compute.pools.get(&pool_id) {
        Some(selection) => selection.clone(),
        None => unsaved_pool_selection(&compute, &pool_id, change)?,
    };
    let (current_machine, failure_domains) = match &selection {
        ComputePoolSelection::Fixed {
            machine,
            failure_domains,
            ..
        }
        | ComputePoolSelection::Autoscale {
            machine,
            failure_domains,
            ..
        } => (machine.clone(), failure_domains.clone()),
    };
    let machine = change.machine.clone().or(current_machine);
    let data_disk_gib = change.data_disk_gib.or(selection.data_disk_gib());
    let invalid = |field: &str, message: String| {
        AlienError::new(ErrorData::ValidationError {
            field: field.to_string(),
            message,
        })
    };

    let next = match (change.machines, change.min, change.max, &selection) {
        (Some(_), Some(_), _, _) | (Some(_), _, Some(_), _) => {
            return Err(invalid(
                "machines",
                "Pass --machines for a fixed pool, or --min and --max for an autoscaling pool, not both."
                    .to_string(),
            ));
        }
        (Some(machines), None, None, _) => ComputePoolSelection::Fixed {
            machines,
            machine,
            failure_domains,
            data_disk_gib,
        },
        (None, None, None, ComputePoolSelection::Fixed { machines, .. }) => {
            ComputePoolSelection::Fixed {
                machines: *machines,
                machine,
                failure_domains,
                data_disk_gib,
            }
        }
        (
            None,
            min,
            max,
            ComputePoolSelection::Autoscale {
                min: cur_min,
                max: cur_max,
                ..
            },
        ) => ComputePoolSelection::Autoscale {
            min: min.unwrap_or(*cur_min),
            max: max.unwrap_or(*cur_max),
            machine,
            failure_domains,
            data_disk_gib,
        },
        (None, Some(min), Some(max), ComputePoolSelection::Fixed { .. }) => {
            ComputePoolSelection::Autoscale {
                min,
                max,
                machine,
                failure_domains,
                data_disk_gib,
            }
        }
        (None, _, _, ComputePoolSelection::Fixed { .. }) => {
            return Err(invalid(
                "min",
                format!(
                    "Pool '{pool_id}' has a fixed machine count. Pass both --min and --max to make it autoscale."
                ),
            ));
        }
    };
    if let ComputePoolSelection::Autoscale { min, max, .. } = &next {
        if min > max {
            return Err(invalid(
                "min",
                format!("--min ({min}) must not be greater than --max ({max})."),
            ));
        }
    }
    compute.pools.insert(pool_id.clone(), next);
    Ok((pool_id, compute))
}

fn saved_compute(detail: &Value) -> Result<Option<ComputeSettings>> {
    match detail.pointer("/stackSettings/compute") {
        None | Some(Value::Null) => Ok(None),
        Some(compute) => serde_json::from_value(compute.clone())
            .into_alien_error()
            .context(ErrorData::JsonError {
                operation: "parse".to_string(),
                reason: "the deployment's saved compute settings".to_string(),
            })
            .map(Some),
    }
}

fn machine_count(count: u32) -> String {
    if count == 1 {
        "1 machine".to_string()
    } else {
        format!("{count} machines")
    }
}

fn describe_pool(selection: &ComputePoolSelection) -> String {
    let (size, machine) = match selection {
        ComputePoolSelection::Fixed {
            machines, machine, ..
        } => (format!("{} (fixed)", machine_count(*machines)), machine),
        ComputePoolSelection::Autoscale {
            min, max, machine, ..
        } => (format!("{min}-{max} machines (autoscale)"), machine),
    };
    match machine {
        Some(machine) => format!("{size}, {machine}"),
        None => size,
    }
}

/// Rejects quota identities the deployment's platform doesn't know, as
/// `alien deploy` does, so a typo fails here instead of in the update.
fn validate_quota_warning_overrides(detail: &Value, overrides: &[String]) -> Result<()> {
    let platform = detail
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let platform = Platform::from_str(platform).map_err(|message| {
        AlienError::new(ErrorData::ValidationError {
            field: "platform".to_string(),
            message,
        })
    })?;
    alien_preflights::quotas::validate_warning_overrides(platform, overrides).context(
        ErrorData::ValidationError {
            field: "quota-warning-override".to_string(),
            message: "Invalid quota warning override".to_string(),
        },
    )
}

/// Builds the compute update body.
///
/// Only the pool map is sent. The API keeps the saved container settings when
/// `containers` is absent, so a concurrent container change isn't reverted.
/// `Some(vec![])` for the overrides clears them.
fn compute_request(
    pools: Option<&HashMap<String, ComputePoolSelection>>,
    quota_warning_overrides: Option<Vec<String>>,
) -> Result<UpdateDeploymentComputeRequest> {
    let mut body = Map::new();
    let pools_json = pools.map(|pools| serde_json::json!(pools));
    if let Some(pools) = &pools_json {
        body.insert("compute".to_string(), serde_json::json!({ "pools": pools }));
    }
    if let Some(overrides) = quota_warning_overrides {
        body.insert(
            "quotaWarningOverrides".to_string(),
            serde_json::json!(overrides),
        );
    }
    let request: UpdateDeploymentComputeRequest = request_body(Value::Object(body), "compute")?;
    if let Some(pools) = &pools_json {
        let sent = serde_json::to_value(&request).into_alien_error().context(
            ErrorData::ValidationError {
                field: "compute".to_string(),
                message: "The compute request could not be serialized".to_string(),
            },
        )?;
        ensure_pool_fields_kept(pools, &sent["compute"]["pools"])?;
    }
    Ok(request)
}

/// What a data disk change does to the pool's machines. Cloud pools replace
/// each machine; Machines hosts are the operator's own and keep running.
fn data_disk_change_note(platform: Option<&str>) -> &'static str {
    if platform == Some("machines") {
        "Hosts already in the pool keep their disks. Hosts that join from now on need the new size."
    } else {
        "Changing this replaces each machine in the pool. Data on the old disks is not kept."
    }
}

/// Refuses a typed request that lost a compute pool field, so a change the API
/// client can't carry fails loudly instead of being dropped. `requested` is the
/// `compute.pools` object asked for; `sent` is the same object after the
/// request went through the typed client.
pub(crate) fn ensure_pool_fields_kept(requested: &Value, sent: &Value) -> Result<()> {
    match dropped_pool_field(requested, sent) {
        Some(dropped) => Err(AlienError::new(ErrorData::ValidationError {
            field: "compute".to_string(),
            message: format!(
                "This CLI's API client cannot send '{dropped}', so the change would be lost. Update the Alien CLI and try again."
            ),
        })),
        None => Ok(()),
    }
}

/// The first `pool.field` the typed request lost, comparing each pool's set
/// fields with what will be sent. A client generated from an older API spec
/// drops fields it doesn't know instead of failing.
fn dropped_pool_field(requested: &Value, sent: &Value) -> Option<String> {
    let requested = requested.as_object()?;
    let mut pool_ids: Vec<&String> = requested.keys().collect();
    pool_ids.sort_unstable();
    for pool_id in pool_ids {
        let Some(fields) = requested[pool_id].as_object() else {
            continue;
        };
        let mut names: Vec<&String> = fields.keys().collect();
        names.sort_unstable();
        for name in names {
            if !fields[name].is_null() && sent[pool_id].get(name) != Some(&fields[name]) {
                return Some(format!("{pool_id}.{name}"));
            }
        }
    }
    None
}

pub(crate) async fn set_compute_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment: &DeploymentDetailResponse,
    change: ComputeChange,
    confirmation: ConfirmationMode,
    json: bool,
) -> Result<()> {
    let deployment_id = deployment.id.as_str();
    if change.pool.is_empty() && change.quota_warning_overrides.is_none() {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "compute".to_string(),
            message: "Nothing to change. Pass --machines, --min/--max, --machine, \
                      --data-disk, --quota-warning-override, or \
                      --clear-quota-warning-overrides."
                .to_string(),
        }));
    }
    if change.pool.is_empty() && change.pool.pool.is_some() {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "pool".to_string(),
            message: "--pool needs --machines, --min/--max, --machine, or --data-disk.".to_string(),
        }));
    }

    let detail = detail_json(deployment)?;
    let mut changed_pool = None;
    let mut changed_data_disk = None;
    let mut pools_to_send = None;
    if !change.pool.is_empty() {
        let current = saved_compute(&detail)?;
        let (pool_id, compute) = apply_pool_change(current.as_ref(), &change.pool)?;
        let saved_data_disk_gib = current
            .as_ref()
            .and_then(|current| current.pools.get(&pool_id))
            .and_then(ComputePoolSelection::data_disk_gib);
        if change.pool.data_disk_gib.is_some() && change.pool.data_disk_gib != saved_data_disk_gib {
            changed_data_disk = Some((saved_data_disk_gib, change.pool.data_disk_gib));
        }
        if matches!(confirmation, ConfirmationMode::Prompt)
            && !prompt_confirm(
                &format!("Scale pool '{pool_id}' to 0 machines? Its workloads stop running."),
                false,
            )?
        {
            println!("{}", dim_label("Nothing changed."));
            return Ok(());
        }
        changed_pool = Some((pool_id.clone(), describe_pool(&compute.pools[&pool_id])));
        pools_to_send = Some(compute.pools);
    }
    if let Some(overrides) = &change.quota_warning_overrides {
        validate_quota_warning_overrides(&detail, overrides)?;
    }
    let body = compute_request(
        pools_to_send.as_ref(),
        change.quota_warning_overrides.clone(),
    )?;

    let response = client
        .update_deployment_compute()
        .id(deployment_id)
        .workspace(workspace)
        .body(body)
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("updating compute for deployment '{deployment_id}'"),
            url: None,
        })?
        .into_inner();
    if json {
        return print_json(&response);
    }
    let response =
        serde_json::to_value(&response)
            .into_alien_error()
            .context(ErrorData::JsonError {
                operation: "serialize".to_string(),
                reason: "the compute update response".to_string(),
            })?;
    if response.get("outcome").and_then(Value::as_str) == Some("unchanged") {
        println!("Compute is already set to these values. Nothing to update.");
        return Ok(());
    }
    println!("{}", success_line("Compute update requested."));
    if let Some((pool_id, description)) = changed_pool {
        println!("{} {pool_id}: {description}", dim_label("Pool"));
    }
    if let Some((old, new)) = changed_data_disk {
        println!(
            "{} {} -> {}",
            dim_label("Data disk"),
            describe_data_disk(old),
            describe_data_disk(new)
        );
        println!(
            "{}",
            data_disk_change_note(detail.get("platform").and_then(Value::as_str))
        );
    }
    if let Some(overrides) = &change.quota_warning_overrides {
        let value = if overrides.is_empty() {
            "none".to_string()
        } else {
            overrides.join(", ")
        };
        println!("{} {value}", dim_label("Quota warning overrides"));
    }
    if let Some(operation_id) = response.pointer("/operation/id").and_then(Value::as_str) {
        println!("{} {operation_id}", dim_label("Operation"));
    }
    println!(
        "{} {}",
        dim_label("Next"),
        command(&format!(
            "alien deployments wait {deployment_id} --for terminal"
        ))
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Endpoint source ranges
// ---------------------------------------------------------------------------

/// What an older platform, which has no such operation, answers: its router's plain 404, which
/// the SDK reports as an unparsable or unexpected response. A platform that knows the operation
/// answers a missing deployment with a coded error instead.
fn platform_lacks_endpoint_source_ranges(error: &AlienError<alien_error::GenericError>) -> bool {
    match error.code.as_str() {
        "UNEXPECTED_RESPONSE" => error.http_status_code == Some(404),
        // The body is the router's default text, not an API error.
        "INVALID_RESPONSE_PAYLOAD" => {
            error
                .context
                .as_ref()
                .and_then(|context| context.get("responseBody"))
                .and_then(Value::as_str)
                == Some("404 Not Found")
        }
        _ => false,
    }
}

pub(crate) async fn set_endpoint_source_ranges_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    ranges: Vec<String>,
    json: bool,
) -> Result<()> {
    alien_core::validate_endpoint_source_ranges(&ranges).map_err(|message| {
        AlienError::new(ErrorData::ValidationError {
            field: "range".to_string(),
            message,
        })
    })?;
    let response = match client
        .update_deployment_endpoint_source_ranges()
        .id(deployment_id)
        .workspace(workspace)
        .body(
            alien_platform_api::types::UpdateDeploymentEndpointSourceRangesBody {
                ranges: ranges.clone(),
            },
        )
        .send()
        .await
        .into_sdk_error()
    {
        Ok(response) => response.into_inner(),
        Err(error) if platform_lacks_endpoint_source_ranges(&error) => {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "command".to_string(),
                message:
                    "This platform does not support limiting endpoints to source ranges yet. \
                          Upgrade the platform, or leave the deployment's endpoints open to anyone."
                        .to_string(),
            }));
        }
        Err(error) => {
            return Err::<(), _>(error).context(ErrorData::ApiRequestFailed {
                message: format!(
                    "updating endpoint source ranges for deployment '{deployment_id}'"
                ),
                url: None,
            });
        }
    };
    if json {
        return print_json(&response);
    }
    let response =
        serde_json::to_value(&response)
            .into_alien_error()
            .context(ErrorData::JsonError {
                operation: "serialize".to_string(),
                reason: "the endpoint source ranges response".to_string(),
            })?;
    if response.get("outcome").and_then(Value::as_str) == Some("unchanged") {
        println!("Endpoint source ranges are already set to this. Nothing to update.");
        return Ok(());
    }
    println!(
        "{}",
        success_line("Endpoint source ranges update requested.")
    );
    let value = if ranges.is_empty() {
        "anyone".to_string()
    } else {
        ranges.join(", ")
    };
    println!("{} {value}", dim_label("Allowed sources"));
    if let Some(operation_id) = response.pointer("/operation/id").and_then(Value::as_str) {
        println!("{} {operation_id}", dim_label("Operation"));
    }
    println!(
        "{} {}",
        dim_label("Next"),
        command(&format!(
            "alien deployments wait {deployment_id} --for terminal"
        ))
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Environment variables
// ---------------------------------------------------------------------------

pub(crate) async fn set_environment_variables_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment: &DeploymentDetailResponse,
    variables: Vec<EnvironmentVariableConfig>,
    confirmation: ConfirmationMode,
    json: bool,
) -> Result<()> {
    let deployment_id = deployment.id.as_str();
    let names: Vec<String> = variables
        .iter()
        .map(|variable| variable.name.as_str().to_string())
        .collect();
    if !json {
        println!(
            "Replacing the environment variables of {} ({deployment_id}).",
            deployment.name.as_str()
        );
        println!(
            "{}",
            dim_label(
                "Variables not listed here are removed. Variables backed by stack inputs are kept; change those with `alien deployments set-inputs`."
            )
        );
    }
    let previous = current_environment(client, workspace, deployment_id).await;
    if !json {
        let affected: Vec<Option<Vec<String>>> = variables
            .iter()
            .map(|variable| target_patterns(variable.target_resources.as_deref()))
            .chain(previous.iter().map(|(_, targets)| targets.clone()))
            .collect();
        print_restart_notice(&detail_json(deployment)?, &affected);
    }
    if matches!(confirmation, ConfirmationMode::Prompt)
        && !prompt_confirm("Replace the environment variables?", false)?
    {
        println!("{}", dim_label("Nothing changed."));
        return Ok(());
    }

    let previous: Vec<String> = previous.into_iter().map(|(name, _)| name).collect();
    let message = save_environment_variables(client, workspace, deployment_id, &variables).await?;
    let dropped: Vec<String> = previous
        .into_iter()
        .filter(|name| !names.contains(name))
        .map(|name| format!("env:{name}"))
        .collect();
    value_access::delete_values_best_effort(client, workspace, deployment_id, &dropped).await;

    if json {
        return print_json(&serde_json::json!({
            "deploymentId": deployment_id,
            "variables": names,
            "message": message,
        }));
    }
    println!("{}", success_line(&message));
    if names.is_empty() {
        println!("{} none", dim_label("Variables"));
    } else {
        println!("{} {}", dim_label("Variables"), names.join(", "));
    }
    println!(
        "{} {}",
        dim_label("Next"),
        command(&format!(
            "alien deployments wait {deployment_id} --for terminal"
        ))
    );
    Ok(())
}

/// The resources that receive a variable, among a deployment's recorded resources, as
/// `(id, type)` sorted by id. A variable without targets reaches every worker, container and
/// daemon of the stack except the containers Alien adds itself.
fn resources_receiving(
    detail: &Value,
    variable_targets: &[Option<Vec<String>>],
) -> Vec<(String, String)> {
    let Some(state) = detail
        .get("stackState")
        .filter(|state| !state.is_null())
        .and_then(|state| serde_json::from_value::<StackState>(state.clone()).ok())
    else {
        return Vec::new();
    };
    let mut receiving: Vec<(String, String)> = state
        .resources
        .iter()
        .filter(|(_, resource)| {
            matches!(
                resource.resource_type.as_str(),
                "worker" | "container" | "daemon"
            )
        })
        .filter(|(id, _)| {
            variable_targets
                .iter()
                .any(|targets| environment_variable_applies(targets, id))
        })
        .map(|(id, resource)| (id.clone(), resource.resource_type.clone()))
        .collect();
    receiving.sort();
    receiving
}

/// Says which resources restart when their environment changes, so a change meant for one
/// resource doesn't surprise the others.
fn print_restart_notice(detail: &Value, variable_targets: &[Option<Vec<String>>]) {
    let receiving = resources_receiving(detail, variable_targets);
    if receiving.is_empty() {
        return;
    }
    println!("These resources restart when their environment changes:");
    for (id, resource_type) in &receiving {
        println!("  {id} ({resource_type})");
    }
    if variable_targets.iter().any(Option::is_none) {
        println!(
            "{}",
            dim_label(
                "Variables without targets reach every resource listed. To limit a variable to some resources, use `--env-targeted KEY=VALUE:resource-id` (or `--secret-targeted`)."
            )
        );
    }
}

/// Target patterns as text; `None` when the variable has no targets.
fn target_patterns(
    targets: Option<&[alien_platform_api::types::EnvironmentVariableConfigTargetResourcesItem]>,
) -> Option<Vec<String>> {
    targets.map(|targets| {
        targets
            .iter()
            .filter_map(|target| serde_json::to_value(target).ok())
            .filter_map(|target| target.as_str().map(str::to_string))
            .collect()
    })
}

/// The variables the deployment has now, as `(name, targets)`. Empty when they cannot be
/// read: the restart notice then covers only the new variables, and removing the manager
/// copies of dropped values is best effort.
async fn current_environment(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
) -> Vec<(String, Option<Vec<String>>)> {
    let current = platform_json(
        client,
        reqwest::Method::GET,
        &format!("/v1/deployments/{deployment_id}/environment-variables"),
        workspace,
        None,
        &format!("reading environment variables of deployment '{deployment_id}'"),
    )
    .await;
    current
        .ok()
        .and_then(|body| {
            body.get("variables")?.as_array().map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        let targets =
                            row.get("targetResources")
                                .and_then(Value::as_array)
                                .map(|targets| {
                                    targets
                                        .iter()
                                        .filter_map(|target| target.as_str().map(str::to_string))
                                        .collect()
                                });
                        Some((row.get("name")?.as_str()?.to_string(), targets))
                    })
                    .collect()
            })
        })
        .unwrap_or_default()
}

/// Replaces the deployment's environment variables and returns the platform's message.
///
/// When the deployment's manager stores values, the values go there and the
/// platform receives only a reference to each. Otherwise the platform receives
/// the values, as it did before managers stored them.
pub(crate) async fn save_environment_variables(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    variables: &[EnvironmentVariableConfig],
) -> Result<String> {
    let rows = variables
        .iter()
        .map(|variable| {
            serde_json::to_value(variable)
                .into_alien_error()
                .context(ErrorData::JsonError {
                    operation: "serialize".to_string(),
                    reason: "an environment variable".to_string(),
                })
        })
        .collect::<Result<Vec<Value>>>()?;
    let writes = rows
        .iter()
        .map(|row| {
            let text = |field: &str| row.get(field).and_then(Value::as_str).unwrap_or_default();
            ValueWrite {
                slot: format!("env:{}", text("name")),
                kind: if text("type") == "secret" {
                    ValueKind::Secret
                } else {
                    ValueKind::Plain
                },
                value: text("value").to_string(),
            }
        })
        .collect::<Vec<_>>();

    let path = format!("/v1/deployments/{deployment_id}/environment-variables");
    let action = format!("updating environment variables for deployment '{deployment_id}'");
    match store_deployment_values(client, workspace, deployment_id, &writes).await? {
        StoredValues::Stored(refs) => {
            let rows: Vec<Value> = rows
                .into_iter()
                .zip(refs)
                .map(|(mut row, reference)| {
                    if let Some(row) = row.as_object_mut() {
                        row.remove("value");
                        row.insert("valueRef".to_string(), serde_json::json!(reference));
                    }
                    row
                })
                .collect();
            let response = platform_json(
                client,
                reqwest::Method::PATCH,
                &path,
                workspace,
                Some(&serde_json::json!({ "variables": rows })),
                &action,
            )
            .await?;
            Ok(response
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Environment variables updated.")
                .to_string())
        }
        StoredValues::OldPath => {
            let body: UpdateDeploymentEnvironmentVariablesRequest =
                request_body(serde_json::json!({ "variables": variables }), "env")?;
            let response = client
                .update_deployment_environment_variables()
                .id(deployment_id)
                .workspace(workspace)
                .body(body)
                .send()
                .await
                .into_sdk_error()
                .context(ErrorData::ApiRequestFailed {
                    message: action,
                    url: None,
                })?
                .into_inner();
            Ok(response.message)
        }
    }
}

// ---------------------------------------------------------------------------
// Stack inputs
// ---------------------------------------------------------------------------

/// Stack input changes for `alien deployments set-inputs`.
#[derive(Debug, Clone, Default)]
pub(crate) struct InputChanges {
    /// `ID=VALUE`, read as `alien deploy --input` reads it.
    pub inputs: Vec<String>,
    /// `ID=VALUE`, read as `alien deploy --secret-input` reads it.
    pub secret_inputs: Vec<String>,
    /// Secret values read by [`read_secret_input_files`], as `(ID, contents)`.
    pub secret_input_files: Vec<(String, String)>,
    /// Input IDs to reset.
    pub clear: Vec<String>,
}

/// Parses `changes` against the inputs the release declares and returns the
/// values to save. Rejects undeclared inputs, an input given twice, and an
/// input that is both set and cleared.
pub(crate) fn input_values_to_save(
    declared: &[&str],
    changes: &InputChanges,
) -> Result<Map<String, Value>> {
    let invalid = |field: &str, message: String| {
        AlienError::new(ErrorData::ValidationError {
            field: field.to_string(),
            message,
        })
    };
    if changes.inputs.is_empty()
        && changes.secret_inputs.is_empty()
        && changes.secret_input_files.is_empty()
        && changes.clear.is_empty()
    {
        return Err(invalid(
            "input",
            "Pass at least one --input ID=VALUE, --secret-input ID=VALUE, \
             --secret-input-file ID=PATH, or --clear ID."
                .to_string(),
        ));
    }
    let check_declared = |id: &str| {
        if declared.contains(&id) {
            return Ok(());
        }
        Err(invalid(
            "input",
            if declared.is_empty() {
                format!("Input '{id}' is not declared: this deployment's release has no stack inputs you can change.")
            } else {
                format!(
                    "Input '{id}' is not declared by this deployment's release. Inputs: {}",
                    declared.join(", ")
                )
            },
        ))
    };

    let mut parsed = Vec::new();
    for arg in &changes.inputs {
        let (id, raw) = crate::commands::deploy::parse_stack_input_arg(arg, "--input")?;
        parsed.push((
            id,
            crate::commands::deploy::parse_raw_stack_input_value(&raw),
        ));
    }
    for arg in &changes.secret_inputs {
        let (id, raw) = crate::commands::deploy::parse_stack_input_arg(arg, "--secret-input")?;
        parsed.push((id, Value::String(raw)));
    }
    for (id, contents) in &changes.secret_input_files {
        parsed.push((id.clone(), Value::String(contents.clone())));
    }

    let mut values = Map::new();
    for (id, value) in parsed {
        check_declared(&id)?;
        if values.insert(id.clone(), value).is_some() {
            return Err(invalid("input", format!("Input '{id}' was given twice.")));
        }
    }
    for id in &changes.clear {
        check_declared(id)?;
        if values.contains_key(id) {
            return Err(invalid(
                "clear",
                format!("Input '{id}' can't be both set and cleared."),
            ));
        }
    }
    Ok(values)
}

/// Reads `--secret-input-file ID=PATH` arguments into `(ID, contents)`. A
/// `PATH` of `-` reads stdin, which only one argument can do, and never an
/// interactive terminal. Every argument is checked before anything is read,
/// so a bad command never waits on stdin. Contents are sent byte for byte,
/// including any trailing newline: a PEM certificate or key keeps its
/// format, and the secret stays out of the command line. Empty contents are
/// refused.
pub(crate) fn read_secret_input_files(args: &[String]) -> Result<Vec<(String, String)>> {
    let parsed = args
        .iter()
        .map(|arg| crate::commands::deploy::parse_stack_input_arg(arg, "--secret-input-file"))
        .collect::<Result<Vec<_>>>()?;
    let invalid = |message: String| {
        AlienError::new(ErrorData::ValidationError {
            field: "secret-input-file".to_string(),
            message,
        })
    };
    let stdin_reads = parsed.iter().filter(|(_, path)| path == "-").count();
    if stdin_reads > 1 {
        return Err(invalid(
            "Only one --secret-input-file can read stdin (-).".to_string(),
        ));
    }
    if stdin_reads == 1 && std::io::stdin().is_terminal() {
        return Err(invalid(
            "--secret-input-file ID=- reads stdin, which is a terminal. \
             Pipe the value in, for example `cat tls.pem | alien ...`, or pass a file path."
                .to_string(),
        ));
    }

    let mut values = Vec::with_capacity(parsed.len());
    for (id, path) in parsed {
        let contents = if path == "-" {
            std::io::read_to_string(std::io::stdin())
                .into_alien_error()
                .context(ErrorData::FileOperationFailed {
                    operation: "read".to_string(),
                    file_path: "stdin".to_string(),
                    reason: format!("reading secret input '{id}'"),
                })?
        } else {
            std::fs::read_to_string(&path).into_alien_error().context(
                ErrorData::FileOperationFailed {
                    operation: "read".to_string(),
                    file_path: path.clone(),
                    reason: format!("reading secret input '{id}'"),
                },
            )?
        };
        if contents.trim().is_empty() {
            let source = if path == "-" { "stdin" } else { path.as_str() };
            return Err(invalid(format!(
                "Secret input '{id}' is empty: {source} has no content."
            )));
        }
        values.push((id, contents));
    }
    Ok(values)
}

async fn fetch_inputs(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
) -> Result<Value> {
    platform_json(
        client,
        reqwest::Method::GET,
        &format!("/v1/deployments/{deployment_id}/inputs"),
        workspace,
        None,
        &format!("reading stack inputs for deployment '{deployment_id}'"),
    )
    .await
}

/// The inputs the deployment's manager holds, as `heldInputIds` lists them.
fn held_input_ids(current: &Value) -> Vec<&str> {
    current
        .get("heldInputIds")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// Splits `values` into the writes for inputs the manager holds and the rest.
/// A held input is stored as JSON text, and as a secret when its kind is.
fn split_held_inputs(
    current: &Value,
    values: &Map<String, Value>,
) -> Result<(Vec<ValueWrite>, Map<String, Value>)> {
    let held = held_input_ids(current);
    let is_secret = |id: &str| {
        current
            .get("inputs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|input| {
                input.get("id").and_then(Value::as_str) == Some(id)
                    && input.get("kind").and_then(Value::as_str) == Some("secret")
            })
    };
    let mut writes = Vec::new();
    let mut platform_values = Map::new();
    for (id, value) in values {
        if held.contains(&id.as_str()) {
            writes.push(ValueWrite {
                slot: format!("input:{id}"),
                kind: if is_secret(id) {
                    ValueKind::Secret
                } else {
                    ValueKind::Plain
                },
                value: serde_json::to_string(value).into_alien_error().context(
                    ErrorData::JsonError {
                        operation: "serialize".to_string(),
                        reason: format!("input '{id}'"),
                    },
                )?,
            });
        } else {
            platform_values.insert(id.clone(), value.clone());
        }
    }
    Ok((writes, platform_values))
}

/// `values`, with each answer for an input the manager holds converted to the
/// input's declared kind.
fn typed_held_answers(current: &Value, values: &Map<String, Value>) -> Result<Map<String, Value>> {
    let held = held_input_ids(current);
    values
        .iter()
        .map(|(id, value)| {
            let value = if held.contains(&id.as_str()) {
                typed_input_value(id, &declared_kind(current, id)?, value)?
            } else {
                value.clone()
            };
            Ok((id.clone(), value))
        })
        .collect()
}

/// The kind `current`, a `GET .../inputs` answer, declares for input `id`.
fn declared_kind(current: &Value, id: &str) -> Result<StackInputKind> {
    let kind = current
        .get("inputs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|input| input.get("id").and_then(Value::as_str) == Some(id))
        .and_then(|input| input.get("kind"))
        .cloned()
        .unwrap_or_default();
    serde_json::from_value(kind)
        .into_alien_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!(
                "the platform returned no kind this CLI knows for input '{id}'. Run `alien upgrade` if this CLI is older than the platform"
            ),
            url: None,
        })
}

/// `value` as `kind`. Answers arrive as text, or a list of strings from
/// `--input`; the platform converts the answers it stores, but the CLI writes
/// the ones the manager holds, and a stored answer must be the JSON of its
/// declared kind. Text is read as the platform reads it, except that an
/// integer must be whole-number text ("3.0" and "1e3" are refused) and list
/// items are trimmed with empty ones dropped, as `alien onboard` reads them.
/// String and secret text is kept byte for byte. Only the type is checked
/// here, not the input's validation rules. A value that isn't a valid `kind`
/// is refused without echoing it, since it may be a secret.
fn typed_input_value(id: &str, kind: &StackInputKind, value: &Value) -> Result<Value> {
    let typed = match (kind, value) {
        (StackInputKind::StringList, Value::Array(_)) => Some(value.clone()),
        (_, Value::String(text)) => match kind {
            StackInputKind::String | StackInputKind::Secret | StackInputKind::Enum => {
                Some(value.clone())
            }
            StackInputKind::Boolean => text.parse::<bool>().ok().map(Value::Bool),
            StackInputKind::Integer => text.parse::<i64>().ok().map(Value::from),
            // A whole number stays a JSON integer: "3" is stored as 3, not 3.0.
            StackInputKind::Number => text.parse::<i64>().ok().map(Value::from).or_else(|| {
                text.parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
            }),
            StackInputKind::StringList => Some(
                text.split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .collect::<Vec<_>>()
                    .into(),
            ),
        },
        _ => None,
    };
    typed.ok_or_else(|| {
        let expected = match kind {
            StackInputKind::String | StackInputKind::Secret | StackInputKind::Enum => {
                "text: pass a single value, not a list"
            }
            StackInputKind::Boolean => "a boolean: pass true or false",
            StackInputKind::Integer => "an integer: pass a whole number",
            StackInputKind::Number => "a number: pass a number such as 3 or 2.5",
            StackInputKind::StringList => "a list: pass comma-separated items",
        };
        AlienError::new(ErrorData::ValidationError {
            field: "input".to_string(),
            message: format!("Input '{id}' is {expected}."),
        })
    })
}

fn print_inputs(inputs: &Value) {
    let definitions = inputs
        .get("inputs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if definitions.is_empty() {
        println!(
            "{}",
            dim_label("This deployment's release declares no stack inputs.")
        );
        return;
    }
    let provided: Vec<&str> = inputs
        .get("providedInputIds")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut table = make_table(&["Input", "Kind", "Required", "Value"]);
    for definition in definitions {
        let id = definition.get("id").and_then(Value::as_str).unwrap_or("-");
        let kind = definition
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let required = definition
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let value = match inputs.pointer(&format!(
            "/values/{}",
            id.replace('~', "~0").replace('/', "~1")
        )) {
            Some(Value::String(value)) => value.clone(),
            Some(value) => value.to_string(),
            None if provided.contains(&id) => "(set)".to_string(),
            None => "-".to_string(),
        };
        table.add_row(vec![
            id.to_string(),
            kind.to_string(),
            if required { "yes" } else { "no" }.to_string(),
            value,
        ]);
    }
    print_table(table);
}

pub(crate) async fn inputs_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    json: bool,
) -> Result<()> {
    let inputs = fetch_inputs(client, workspace, deployment_id).await?;
    if json {
        return print_json(&inputs);
    }
    print_inputs(&inputs);
    Ok(())
}

/// Saves input values and resets `clear` on a deployment, and returns the platform's answer.
///
/// `current` is the deployment's `GET .../inputs` answer. Inputs its manager holds go to the
/// manager and the platform receives a reference; the rest go to the platform.
pub(crate) async fn save_inputs(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    current: &Value,
    values: &Map<String, Value>,
    clear: &[String],
) -> Result<Value> {
    let values = &typed_held_answers(current, values)?;
    let (writes, mut platform_values) = split_held_inputs(current, values)?;
    let mut value_refs = Map::new();
    match store_deployment_values(client, workspace, deployment_id, &writes).await? {
        StoredValues::Stored(refs) => {
            for (write, reference) in writes.iter().zip(refs) {
                let id = write.slot.trim_start_matches("input:").to_string();
                value_refs.insert(id, serde_json::json!(reference));
            }
        }
        StoredValues::OldPath => {
            for write in &writes {
                let id = write.slot.trim_start_matches("input:");
                platform_values.insert(id.to_string(), values[id].clone());
            }
        }
    }

    let mut request = serde_json::json!({ "inputValues": platform_values, "clearInputIds": clear });
    if !value_refs.is_empty() {
        request["inputValueRefs"] = Value::Object(value_refs);
    }
    let response = platform_json(
        client,
        reqwest::Method::PATCH,
        &format!("/v1/deployments/{deployment_id}/inputs"),
        workspace,
        Some(&request),
        &format!("updating stack inputs for deployment '{deployment_id}'"),
    )
    .await?;
    let held = held_input_ids(current);
    let dropped: Vec<String> = clear
        .iter()
        .filter(|id| held.contains(&id.as_str()))
        .map(|id| format!("input:{id}"))
        .collect();
    value_access::delete_values_best_effort(client, workspace, deployment_id, &dropped).await;
    Ok(response)
}

/// Stores the answers a platform refused at creation on the deployment that was created without them.
pub(crate) async fn store_created_inputs(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    values: &Map<String, Value>,
) -> Result<()> {
    let current = fetch_inputs(client, workspace, deployment_id).await?;
    save_inputs(client, workspace, deployment_id, &current, values, &[]).await?;
    Ok(())
}

pub(crate) async fn set_inputs_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    changes: InputChanges,
    json: bool,
) -> Result<()> {
    let current = fetch_inputs(client, workspace, deployment_id).await?;
    let declared: Vec<&str> = current
        .get("inputs")
        .and_then(Value::as_array)
        .map(|inputs| {
            inputs
                .iter()
                .filter_map(|input| input.get("id")?.as_str())
                .collect()
        })
        .unwrap_or_default();
    let values = input_values_to_save(&declared, &changes)?;
    let response = save_inputs(
        client,
        workspace,
        deployment_id,
        &current,
        &values,
        &changes.clear,
    )
    .await?;

    if json {
        return print_json(&response);
    }
    if response.get("outcome").and_then(Value::as_str) == Some("unchanged") {
        println!("Inputs already have these values. Nothing to update.");
        return Ok(());
    }
    println!("{}", success_line("Stack inputs saved."));
    print_inputs(&response);
    if response
        .get("runtimeUpdateRequested")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        println!(
            "{} {}",
            dim_label("Next"),
            command(&format!(
                "alien deployments wait {deployment_id} --for terminal"
            ))
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Health check
// ---------------------------------------------------------------------------

pub(crate) async fn check_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    json: bool,
) -> Result<()> {
    let response = client
        .request_deployment_check()
        .id(deployment_id)
        .workspace(workspace)
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("requesting a health check for deployment '{deployment_id}'"),
            url: None,
        })?
        .into_inner();
    if json {
        return print_json(&response);
    }
    println!(
        "{}",
        success_line(&format!(
            "Health check requested at {}.",
            response.requested_at.to_rfc3339()
        ))
    );
    println!(
        "{}",
        dim_label("The manager checks the deployment's resources on its next pass.")
    );
    println!(
        "{} {}",
        dim_label("Next"),
        command(&format!("alien deployments resources {deployment_id}"))
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Machines
// ---------------------------------------------------------------------------

pub(crate) async fn drain_machine_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    machine_id: &str,
    deadline: Option<Duration>,
    force: bool,
    confirmation: ConfirmationMode,
    json: bool,
) -> Result<()> {
    if matches!(confirmation, ConfirmationMode::Prompt) {
        println!(
            "{}",
            dim_label("A forced drain stops the machine's replicas without waiting for healthy replacements.")
        );
        if !prompt_confirm(&format!("Force-drain machine {machine_id}?"), false)? {
            println!("{}", dim_label("Nothing changed."));
            return Ok(());
        }
    }
    let body: DrainMachinesMachineRequest = request_body(
        serde_json::json!({
            "deadlineSeconds": deadline.map(|deadline| deadline.as_secs()),
            "force": force,
        }),
        "deadline",
    )?;
    let response = client
        .drain_machines_machine()
        .id(deployment_id)
        .machine_id(machine_id)
        .workspace(workspace)
        .body(body)
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("draining machine '{machine_id}' of deployment '{deployment_id}'"),
            url: None,
        })?
        .into_inner();
    if json {
        return print_json(&response);
    }
    if response.requested {
        println!(
            "{}",
            success_line(&format!("Drain requested for {machine_id}."))
        );
        println!(
            "{}",
            dim_label("Workloads move off the machine. Undo with `alien deployments cancel-machine-drain`.")
        );
    } else {
        println!("Machine {machine_id} was not drained.");
    }
    println!(
        "{} {}",
        dim_label("Next"),
        command(&format!("alien deployments machines {deployment_id}"))
    );
    Ok(())
}

pub(crate) async fn cancel_machine_drain_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    machine_id: &str,
    json: bool,
) -> Result<()> {
    let response = client
        .cancel_machines_machine_drain()
        .id(deployment_id)
        .machine_id(machine_id)
        .workspace(workspace)
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!(
                "cancelling the drain of machine '{machine_id}' of deployment '{deployment_id}'"
            ),
            url: None,
        })?
        .into_inner();
    if json {
        return print_json(&response);
    }
    if response.cancelled {
        println!(
            "{}",
            success_line(&format!("Drain cancelled for {machine_id}."))
        );
    } else {
        println!("Machine {machine_id} had no drain to cancel.");
    }
    Ok(())
}

pub(crate) async fn remove_machine_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    machine_id: &str,
    confirmation: ConfirmationMode,
    json: bool,
) -> Result<()> {
    if !json {
        println!("Removing machine {machine_id} from deployment {deployment_id}.");
        println!(
            "{}",
            dim_label("The machine is forgotten and can't rejoin with its old identity. Drain it first so its workloads move.")
        );
    }
    if matches!(confirmation, ConfirmationMode::Prompt)
        && !prompt_confirm("Remove this machine?", false)?
    {
        println!("{}", dim_label("Nothing changed."));
        return Ok(());
    }
    let response = client
        .remove_machines_machine()
        .id(deployment_id)
        .machine_id(machine_id)
        .workspace(workspace)
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("removing machine '{machine_id}' from deployment '{deployment_id}'"),
            url: None,
        })?
        .into_inner();
    if json {
        return print_json(&response);
    }
    if response.removed {
        println!(
            "{}",
            success_line(&format!("Machine {machine_id} removed."))
        );
    } else {
        println!("Machine {machine_id} was not found on this deployment.");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Machine join tokens
// ---------------------------------------------------------------------------

/// Whether a join token still lets a host join. A token stops working once it
/// is revoked, past its expiry, or out of joins.
fn join_token_status(
    revoked: bool,
    expires_at: Option<&str>,
    join_count: i64,
    max_joins: Option<i64>,
    now: chrono::DateTime<chrono::Utc>,
) -> &'static str {
    let expired = expires_at
        .and_then(|expires_at| chrono::DateTime::parse_from_rfc3339(expires_at).ok())
        .is_some_and(|expires_at| expires_at <= now);
    if revoked {
        "revoked"
    } else if expired {
        "expired"
    } else if max_joins.is_some_and(|max| join_count >= max) {
        "exhausted"
    } else {
        "active"
    }
}

pub(crate) async fn list_join_tokens_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    json: bool,
) -> Result<()> {
    let response = client
        .list_machines_join_tokens()
        .id(deployment_id)
        .workspace(workspace)
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("listing join tokens for deployment '{deployment_id}'"),
            url: None,
        })?
        .into_inner();
    if json {
        return print_json(&response);
    }
    if response.tokens.is_empty() {
        println!("{}", dim_label("No join tokens."));
        println!(
            "{} {}",
            dim_label("Next"),
            command(&format!(
                "alien deployments join-tokens create {deployment_id}"
            ))
        );
        return Ok(());
    }
    let now = chrono::Utc::now();
    let mut table = make_table(&[
        "Token",
        "Status",
        "Joins",
        "Expires",
        "Created",
        "Last used",
    ]);
    for token in response.tokens {
        let status = join_token_status(
            token.revoked_at.is_some(),
            token.expires_at.as_deref(),
            token.join_count,
            token.max_joins,
            now,
        );
        let joins = match token.max_joins {
            Some(max) => format!("{}/{max}", token.join_count),
            None => token.join_count.to_string(),
        };
        table.add_row(vec![
            token.id,
            status.to_string(),
            joins,
            token.expires_at.unwrap_or_else(|| "never".to_string()),
            token.created_at,
            token.last_used_at.unwrap_or_else(|| "-".to_string()),
        ]);
    }
    print_table(table);
    Ok(())
}

fn print_new_join_token(
    deployment_id: &str,
    token_id: &str,
    join_token: &str,
    cli_command_name: Option<&str>,
    cli_install_script_url: Option<&str>,
) {
    println!("{} {token_id}", dim_label("Token"));
    println!();
    println!(
        "{}",
        dim_label("Run this on each Linux host to join it. The token is shown only once.")
    );
    println!(
        "{}",
        crate::commands::deploy::machines_join_command(
            cli_command_name.unwrap_or("alien-deploy"),
            cli_install_script_url,
            join_token,
        )
    );
    println!();
    println!(
        "{} {}",
        dim_label("Next"),
        command(&format!("alien deployments machines {deployment_id}"))
    );
}

pub(crate) async fn create_join_token_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    json: bool,
) -> Result<()> {
    let response = client
        .create_machines_join_token()
        .id(deployment_id)
        .workspace(workspace)
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("creating a join token for deployment '{deployment_id}'"),
            url: None,
        })?
        .into_inner();
    if json {
        return print_json(&response);
    }
    println!(
        "{}",
        success_line("Join token created. Existing tokens keep working.")
    );
    let join_token = crate::commands::deploy::host_join_token(
        &response.join_token,
        &response.control_plane_url,
        &response.cluster_id,
    )?;
    print_new_join_token(
        deployment_id,
        &response.token.id,
        &join_token,
        response.cli_command_name.as_deref(),
        response.cli_install_script_url.as_deref(),
    );
    Ok(())
}

pub(crate) async fn rotate_join_token_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    confirmation: ConfirmationMode,
    json: bool,
) -> Result<()> {
    if !json {
        println!("Rotating the join tokens of deployment {deployment_id}.");
        println!(
            "{}",
            dim_label(
                "Every existing join token is revoked. Hosts that already joined keep running."
            )
        );
    }
    if matches!(confirmation, ConfirmationMode::Prompt)
        && !prompt_confirm("Revoke every join token and create a new one?", false)?
    {
        println!("{}", dim_label("Nothing changed."));
        return Ok(());
    }
    let response = client
        .rotate_machines_join_token()
        .id(deployment_id)
        .workspace(workspace)
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("rotating join tokens for deployment '{deployment_id}'"),
            url: None,
        })?
        .into_inner();
    if json {
        return print_json(&response);
    }
    println!(
        "{}",
        success_line("Join tokens rotated. Earlier tokens no longer work.")
    );
    let join_token = crate::commands::deploy::host_join_token(
        &response.join_token,
        &response.control_plane_url,
        &response.cluster_id,
    )?;
    print_new_join_token(
        deployment_id,
        &response.token.id,
        &join_token,
        response.cli_command_name.as_deref(),
        response.cli_install_script_url.as_deref(),
    );
    Ok(())
}

pub(crate) async fn revoke_join_token_task(
    client: &alien_platform_api::Client,
    workspace: &str,
    deployment_id: &str,
    token_id: &str,
    confirmation: ConfirmationMode,
    json: bool,
) -> Result<()> {
    if matches!(confirmation, ConfirmationMode::Prompt)
        && !prompt_confirm(&format!("Revoke join token {token_id}?"), false)?
    {
        println!("{}", dim_label("Nothing changed."));
        return Ok(());
    }
    let response = client
        .revoke_machines_join_token()
        .id(deployment_id)
        .token_id(token_id)
        .workspace(workspace)
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("revoking join token '{token_id}' of deployment '{deployment_id}'"),
            url: None,
        })?
        .into_inner();
    if json {
        return print_json(&response);
    }
    if response.revoked {
        println!(
            "{}",
            success_line(&format!(
                "Join token {token_id} revoked. Hosts that already joined keep running."
            ))
        );
    } else {
        println!("Join token {token_id} was already revoked or doesn't exist.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::FailureDomainSelection;
    use std::collections::HashMap;

    fn compute(pools: Vec<(&str, ComputePoolSelection)>) -> ComputeSettings {
        ComputeSettings {
            pools: pools
                .into_iter()
                .map(|(id, selection)| (id.to_string(), selection))
                .collect::<HashMap<_, _>>(),
            containers: HashMap::new(),
        }
    }

    fn fixed(machines: u32, machine: Option<&str>) -> ComputePoolSelection {
        ComputePoolSelection::Fixed {
            machines,
            machine: machine.map(str::to_string),
            failure_domains: Some(FailureDomainSelection {
                spread: 2,
                selected_failure_domains: vec!["us-east-2a".into(), "us-east-2b".into()],
            }),
            data_disk_gib: None,
        }
    }

    #[test]
    fn changing_one_pool_sends_every_other_pool_unchanged() {
        let current = compute(vec![
            ("general", fixed(2, Some("t3.medium"))),
            (
                "gpu",
                ComputePoolSelection::Autoscale {
                    min: 0,
                    max: 4,
                    machine: Some("g5.xlarge".into()),
                    failure_domains: None,
                    data_disk_gib: None,
                },
            ),
        ]);
        let (pool, next) = apply_pool_change(
            Some(&current),
            &PoolChange {
                pool: Some("general".into()),
                machines: Some(5),
                ..PoolChange::default()
            },
        )
        .expect("count change applies");

        assert_eq!(pool, "general");
        assert_eq!(next.pools["general"], fixed(5, Some("t3.medium")));
        assert_eq!(next.pools["gpu"], current.pools["gpu"]);
        assert_eq!(next.pools.len(), 2);
    }

    #[test]
    fn switching_modes_keeps_machine_type_and_placement() {
        let current = compute(vec![("general", fixed(2, Some("t3.medium")))]);
        let (_, autoscale) = apply_pool_change(
            Some(&current),
            &PoolChange {
                min: Some(1),
                max: Some(6),
                ..PoolChange::default()
            },
        )
        .expect("fixed pool becomes autoscaling");
        let ComputePoolSelection::Fixed {
            failure_domains, ..
        } = current.pools["general"].clone()
        else {
            unreachable!()
        };
        assert_eq!(
            autoscale.pools["general"],
            ComputePoolSelection::Autoscale {
                min: 1,
                max: 6,
                machine: Some("t3.medium".into()),
                failure_domains: failure_domains.clone(),
                data_disk_gib: None,
            }
        );

        let (_, resized) = apply_pool_change(
            Some(&autoscale),
            &PoolChange {
                max: Some(10),
                machine: Some("m6i.large".into()),
                ..PoolChange::default()
            },
        )
        .expect("one bound changes");
        assert_eq!(
            resized.pools["general"],
            ComputePoolSelection::Autoscale {
                min: 1,
                max: 10,
                machine: Some("m6i.large".into()),
                failure_domains,
                data_disk_gib: None,
            }
        );
    }

    #[test]
    fn a_pool_with_no_saved_choice_is_sent_with_the_size_given() {
        let current = compute(vec![("general", fixed(2, Some("t3.medium")))]);
        let set = |change: PoolChange| {
            let (pool, next) = apply_pool_change(
                Some(&current),
                &PoolChange {
                    pool: Some("telemetry".into()),
                    ..change
                },
            )
            .expect("a full size is enough");
            assert_eq!(pool, "telemetry");
            assert_eq!(next.pools["general"], current.pools["general"]);
            assert_eq!(next.pools.len(), 2);
            next.pools["telemetry"].clone()
        };
        assert_eq!(
            set(PoolChange {
                machines: Some(2),
                machine: Some("m7i.large".into()),
                ..PoolChange::default()
            }),
            ComputePoolSelection::Fixed {
                machines: 2,
                machine: Some("m7i.large".into()),
                failure_domains: None,
                data_disk_gib: None,
            }
        );
        assert_eq!(
            set(PoolChange {
                min: Some(1),
                max: Some(3),
                ..PoolChange::default()
            }),
            ComputePoolSelection::Autoscale {
                min: 1,
                max: 3,
                machine: None,
                failure_domains: None,
                data_disk_gib: None,
            }
        );
    }

    #[test]
    fn refuses_ambiguous_or_incomplete_pool_changes() {
        let two = compute(vec![("a", fixed(1, None)), ("b", fixed(1, None))]);
        let error = apply_pool_change(
            Some(&two),
            &PoolChange {
                machines: Some(3),
                ..PoolChange::default()
            },
        )
        .expect_err("two pools need --pool");
        assert!(error.to_string().contains("a, b"), "{error}");

        let error = apply_pool_change(
            Some(&two),
            &PoolChange {
                pool: Some("c".into()),
                machine: Some("m7i.large".into()),
                ..PoolChange::default()
            },
        )
        .expect_err("a pool with no saved choice needs a size");
        assert!(error.to_string().contains("'c'"), "{error}");
        assert!(error.to_string().contains("--machines"), "{error}");

        let one = compute(vec![("a", fixed(1, None))]);
        apply_pool_change(
            Some(&one),
            &PoolChange {
                max: Some(3),
                ..PoolChange::default()
            },
        )
        .expect_err("fixed to autoscale needs both bounds");
        apply_pool_change(
            Some(&one),
            &PoolChange {
                min: Some(4),
                max: Some(3),
                ..PoolChange::default()
            },
        )
        .expect_err("min above max");
        apply_pool_change(
            None,
            &PoolChange {
                machines: Some(1),
                ..PoolChange::default()
            },
        )
        .expect_err("no pools");
    }

    #[test]
    fn compute_body_sends_pools_without_containers() {
        let mut current = compute(vec![("general", fixed(2, Some("t3.medium")))]);
        current.containers.insert(
            "api".to_string(),
            serde_json::from_value(serde_json::json!({"cpu": 1.0, "memory": "1Gi"}))
                .expect("container settings"),
        );
        let (_, next) = apply_pool_change(
            Some(&current),
            &PoolChange {
                machines: Some(3),
                ..PoolChange::default()
            },
        )
        .expect("count change applies");
        let body = compute_request(Some(&next.pools), None).expect("request type accepts pools");
        let sent = serde_json::to_value(&body).expect("serialize request");
        // The saved container settings are not sent back: the API keeps them.
        assert_eq!(
            sent,
            serde_json::json!({"compute": {"pools": serde_json::to_value(&next.pools).unwrap()}})
        );
        assert_eq!(sent["compute"]["pools"]["general"]["machines"], 3);
        assert_eq!(sent["compute"]["pools"]["general"]["machine"], "t3.medium");
    }

    #[test]
    fn data_disk_sizes_parse_as_whole_gib() {
        assert_eq!(parse_data_disk_gib("50Gi"), Ok(50));
        assert_eq!(parse_data_disk_gib("1Ti"), Ok(1024));
        assert_eq!(parse_data_disk_gib("200"), Ok(200));
        assert_eq!(parse_data_disk_gib("0"), Ok(0));
        for invalid in ["1.5Ti", "50G", "-1", "", "5000000Ti"] {
            assert!(parse_data_disk_gib(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn a_data_disk_choice_survives_other_changes_and_reaches_the_request() {
        let mut saved = fixed(2, Some("m8i.large"));
        if let ComputePoolSelection::Fixed { data_disk_gib, .. } = &mut saved {
            *data_disk_gib = Some(200);
        }
        let current = compute(vec![("general", saved)]);

        // Changing the machine count keeps the saved disk size.
        let (_, next) = apply_pool_change(
            Some(&current),
            &PoolChange {
                machines: Some(3),
                ..PoolChange::default()
            },
        )
        .expect("count change applies");
        assert_eq!(next.pools["general"].data_disk_gib(), Some(200));

        // Switching to autoscaling keeps it too, and --data-disk replaces it.
        let (_, next) = apply_pool_change(
            Some(&current),
            &PoolChange {
                min: Some(1),
                max: Some(4),
                data_disk_gib: Some(0),
                ..PoolChange::default()
            },
        )
        .expect("mode and disk change applies");
        assert_eq!(next.pools["general"].data_disk_gib(), Some(0));

        // The typed request carries the choice, including 0 (no data disk).
        let request = compute_request(Some(&next.pools), None).expect("the choice can be sent");
        let sent = serde_json::to_value(&request).expect("request serializes");
        assert_eq!(sent["compute"]["pools"]["general"]["dataDiskGib"], 0);
        assert_eq!(sent["compute"]["pools"]["general"]["min"], 1);
        assert_eq!(sent["compute"]["pools"]["general"]["max"], 4);
    }

    #[test]
    fn a_field_the_api_client_drops_is_an_error_not_a_lost_change() {
        let requested = serde_json::json!({
            "general": { "mode": "fixed", "machines": 2, "dataDiskGib": 50, "machine": null }
        });
        let sent = serde_json::json!({ "general": { "mode": "fixed", "machines": 2 } });
        assert_eq!(
            dropped_pool_field(&requested, &sent).as_deref(),
            Some("general.dataDiskGib")
        );
        let sent = serde_json::json!({
            "general": { "mode": "fixed", "machines": 2, "dataDiskGib": 50, "failure_domains": null }
        });
        assert_eq!(dropped_pool_field(&requested, &sent), None);
    }

    #[tokio::test]
    async fn clearing_quota_warning_overrides_sends_an_empty_list() {
        let server = httpmock::MockServer::start_async().await;
        let clear = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PATCH)
                    .path("/v1/deployments/dep_0c29fq4a2yjb7kx3smwdgxlcxd7f/compute")
                    .query_param("workspace", "my-workspace")
                    .json_body(serde_json::json!({"quotaWarningOverrides": []}));
                then.status(200)
                    .json_body(serde_json::json!({"outcome": "accepted", "operation": null}));
            })
            .await;
        let client = alien_platform_api::Client::new(&server.base_url());
        client
            .update_deployment_compute()
            .id("dep_0c29fq4a2yjb7kx3smwdgxlcxd7f")
            .workspace("my-workspace")
            .body(compute_request(None, Some(Vec::new())).expect("clear body"))
            .send()
            .await
            .expect("clear request matches");
        clear.assert_async().await;

        let unchanged = serde_json::to_value(compute_request(None, None).expect("empty body"))
            .expect("serialize request");
        assert_eq!(unchanged, serde_json::json!({}));
    }

    const SOURCE_RANGES_DEPLOYMENT: &str = "dep_0c29fq4a2yjb7kx3smwdgxlcxd7f";

    #[tokio::test]
    async fn setting_and_clearing_source_ranges_send_the_list_and_an_empty_list() {
        let server = httpmock::MockServer::start_async().await;
        let path = format!("/v1/deployments/{SOURCE_RANGES_DEPLOYMENT}/endpoint-source-ranges");
        let set = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PATCH)
                    .path(path.as_str())
                    .query_param("workspace", "my-workspace")
                    .json_body(serde_json::json!({"ranges": ["203.0.113.0/24", "2001:db8::/32"]}));
                then.status(200)
                    .json_body(serde_json::json!({"outcome": "unchanged", "operation": null}));
            })
            .await;
        let clear = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PATCH)
                    .path(path.as_str())
                    .json_body(serde_json::json!({"ranges": []}));
                then.status(200)
                    .json_body(serde_json::json!({"outcome": "unchanged", "operation": null}));
            })
            .await;
        let client = alien_platform_api::Client::new(&server.base_url());
        let deployment = SOURCE_RANGES_DEPLOYMENT;
        set_endpoint_source_ranges_task(
            &client,
            "my-workspace",
            deployment,
            vec!["203.0.113.0/24".into(), "2001:db8::/32".into()],
            true,
        )
        .await
        .expect("set");
        set.assert_async().await;
        set_endpoint_source_ranges_task(&client, "my-workspace", deployment, Vec::new(), true)
            .await
            .expect("clear");
        clear.assert_async().await;
    }

    #[tokio::test]
    async fn invalid_ranges_are_refused_before_any_request() {
        let server = httpmock::MockServer::start_async().await;
        let any = server
            .mock_async(|when, then| {
                when.any_request();
                then.status(200);
            })
            .await;
        let client = alien_platform_api::Client::new(&server.base_url());
        let error = set_endpoint_source_ranges_task(
            &client,
            "my-workspace",
            SOURCE_RANGES_DEPLOYMENT,
            vec!["203.0.113.5/24".into()],
            true,
        )
        .await
        .expect_err("host bits are refused");
        assert!(
            error.message.contains("203.0.113.5/24"),
            "{}",
            error.message
        );
        assert_eq!(any.hits_async().await, 0);
    }

    #[tokio::test]
    async fn an_older_platform_without_the_operation_gets_a_clear_message() {
        let server = httpmock::MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PATCH);
                // The router's default answer for a path it has no route for.
                then.status(404).body("404 Not Found");
            })
            .await;
        let client = alien_platform_api::Client::new(&server.base_url());
        let error = set_endpoint_source_ranges_task(
            &client,
            "my-workspace",
            SOURCE_RANGES_DEPLOYMENT,
            vec!["203.0.113.0/24".into()],
            true,
        )
        .await
        .expect_err("an old platform has no such route");
        assert!(
            error
                .message
                .contains("does not support limiting endpoints to source ranges"),
            "{}",
            error.message
        );
    }

    #[tokio::test]
    async fn a_missing_deployment_is_not_mistaken_for_an_older_platform() {
        let server = httpmock::MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PATCH);
                then.status(404).json_body(serde_json::json!({
                    "code": "DEPLOYMENT_NOT_FOUND",
                    "message": "Deployment not found",
                    "retryable": false,
                    "internal": false,
                    "httpStatusCode": 404
                }));
            })
            .await;
        let client = alien_platform_api::Client::new(&server.base_url());
        let error = set_endpoint_source_ranges_task(
            &client,
            "my-workspace",
            SOURCE_RANGES_DEPLOYMENT,
            Vec::new(),
            true,
        )
        .await
        .expect_err("deployment is missing");
        assert!(
            !error.message.contains("does not support"),
            "{}",
            error.message
        );
        assert_eq!(error.http_status_code, Some(404));
    }

    #[test]
    fn join_token_status_shows_tokens_that_no_longer_work() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let past = Some("2026-06-01T11:59:59Z");
        let future = Some("2026-06-02T00:00:00Z");
        assert_eq!(join_token_status(false, None, 3, None, now), "active");
        assert_eq!(join_token_status(false, future, 1, Some(2), now), "active");
        assert_eq!(join_token_status(false, past, 0, None, now), "expired");
        assert_eq!(
            join_token_status(false, future, 2, Some(2), now),
            "exhausted"
        );
        assert_eq!(join_token_status(true, past, 2, Some(2), now), "revoked");
    }

    #[test]
    fn input_changes_parse_like_deploy_and_reject_conflicts() {
        let declared = ["region", "domains", "token"];
        let changes = |inputs: &[&str], secret_inputs: &[&str], clear: &[&str]| InputChanges {
            inputs: inputs.iter().map(|value| value.to_string()).collect(),
            secret_inputs: secret_inputs
                .iter()
                .map(|value| value.to_string())
                .collect(),
            secret_input_files: Vec::new(),
            clear: clear.iter().map(|value| value.to_string()).collect(),
        };

        let values = input_values_to_save(
            &declared,
            &changes(
                &["region=us-east-2", r#"domains=["a.example","b.example"]"#],
                &[r#"token=["not","a","list"]"#],
                &[],
            ),
        )
        .expect("declared inputs parse");
        assert_eq!(values["region"], serde_json::json!("us-east-2"));
        assert_eq!(
            values["domains"],
            serde_json::json!(["a.example", "b.example"])
        );
        // A secret is sent as typed, even when it looks like JSON.
        assert_eq!(values["token"], serde_json::json!(r#"["not","a","list"]"#));

        let error = |changes: InputChanges| {
            input_values_to_save(&declared, &changes)
                .expect_err("rejected")
                .to_string()
        };
        assert!(error(changes(&["zone=a"], &[], &[])).contains("'zone'"));
        assert!(error(changes(&[], &[], &["zone"])).contains("'zone'"));
        assert!(error(changes(&["region=a"], &["region=b"], &[])).contains("twice"));
        assert!(error(changes(&["region=a"], &[], &["region"])).contains("set and cleared"));
        assert!(error(changes(&["region"], &[], &[])).contains("id=value"));
        assert!(error(changes(&[], &[], &[])).contains("at least one"));
        assert!(
            input_values_to_save(&declared, &changes(&[], &[], &["region"]))
                .expect("clear only")
                .is_empty()
        );
    }

    #[test]
    fn secret_input_files_keep_their_contents_and_conflicts_are_rejected() {
        let pem = "-----BEGIN CERTIFICATE-----\nMIIBszCCAVmg\n-----END CERTIFICATE-----\n";
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("tls.pem");
        std::fs::write(&path, pem).expect("write pem");

        let files =
            read_secret_input_files(&[format!("token={}", path.display())]).expect("file is read");
        assert_eq!(files, vec![("token".to_string(), pem.to_string())]);

        let declared = ["token", "region"];
        let with_files = |secret_inputs: &[&str]| InputChanges {
            secret_inputs: secret_inputs
                .iter()
                .map(|value| value.to_string())
                .collect(),
            secret_input_files: files.clone(),
            ..InputChanges::default()
        };
        let values = input_values_to_save(&declared, &with_files(&[])).expect("file value saves");
        assert_eq!(values["token"], serde_json::json!(pem));
        assert_eq!(values.len(), 1);
        let twice = input_values_to_save(&declared, &with_files(&["token=inline"]))
            .expect_err("same input from argv and a file")
            .to_string();
        assert!(twice.contains("'token' was given twice"), "{twice}");

        let missing = dir.path().join("missing.pem");
        let error = read_secret_input_files(&[format!("token={}", missing.display())])
            .expect_err("missing file")
            .to_string();
        assert!(error.contains(&missing.display().to_string()), "{error}");
        let error = read_secret_input_files(&["tls.pem".to_string()])
            .expect_err("no id")
            .to_string();
        assert!(error.contains("ID=PATH"), "{error}");
        let empty = dir.path().join("empty.pem");
        std::fs::write(&empty, "\n").expect("write empty file");
        let error = read_secret_input_files(&[format!("token={}", empty.display())])
            .expect_err("empty file")
            .to_string();
        assert!(error.contains("'token' is empty"), "{error}");
        // Rejected before reading: this would otherwise block on the test's stdin.
        let error = read_secret_input_files(&["cert=-".to_string(), "key=-".to_string()])
            .expect_err("stdin twice")
            .to_string();
        assert!(error.contains("Only one --secret-input-file"), "{error}");
    }
}
