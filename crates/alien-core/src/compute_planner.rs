//! Deployment-time compute planner.
//!
//! The planner turns portable stack requirements plus a target platform into a
//! renderable set of recommended deployment choices. It does not mutate the
//! stack and does not require database access.

use crate::{
    instance_catalog::{self, Architecture, InstanceFamily, WorkloadRequirements},
    CapacityGroup, CapacityGroupScalePolicy, ComputeChoiceRange, ComputePoolSelection, Container,
    Daemon, ErrorData, FailureDomainSelection, GpuSpec, MachineProfile, Platform, ResourceSpec,
    Stack, StackState,
};
use alien_error::{AlienError, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Full compute plan for one stack/platform pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ComputePlan {
    /// Planned pools in stable pool-id order.
    pub pools: Vec<ComputePoolPlan>,
    /// Containers whose per-replica allocation can be chosen during setup.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub containers: Vec<ContainerResourcePlan>,
}

/// Deployment-time resource controls and effective allocation for one container.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ContainerResourcePlan {
    /// Stable container resource ID.
    pub container_id: String,
    /// Allowed allocations declared in the release.
    pub choices: crate::ContainerResourceChoices,
    /// Effective per-replica CPU reservation and limit.
    pub cpu: ResourceSpec,
    /// Effective per-replica memory reservation and limit.
    pub memory: ResourceSpec,
    /// Effective persistent capacity per replica, in GiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_size_gib: Option<u32>,
    /// Installed capacity, or the provider minimum for a new volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_volume_size_gib: Option<u32>,
    /// Maximum supported capacity for this provider, in GiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_volume_size_gib: Option<u32>,
}

/// Planner output for one compute pool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ComputePoolPlan {
    /// Pool ID from the stack or derived default.
    pub pool_id: String,
    /// Workloads assigned to this pool.
    pub workloads: Vec<String>,
    /// Aggregated requirements used for machine selection.
    pub requirements: MachineProfile,
    /// Allowed scale policy declared by source or derived for generated pools.
    pub scale: CapacityGroupScalePolicy,
    /// Recommended or user-selected deployment choice.
    pub selected: ComputePoolSelection,
    /// Planner-recommended default.
    pub recommended: ComputePoolSelection,
    /// Every catalog machine for the platform, in catalog order (series order within each
    /// category, then vCPU). `available` marks the ones that can run this pool. Empty for local
    /// and Kubernetes.
    pub machines: Vec<ComputeMachineOption>,
    /// Data disk sizes this deployment may choose, when the pool declares a data disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_disk: Option<ComputePoolDataDiskPlan>,
    /// Validation errors for supplied deployment settings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    /// Daemon room failures of a settled pool ([`DaemonRoom::settled_pools`]), which the
    /// deployment logs and goes ahead with. Not part of the API.
    #[serde(skip)]
    pub warnings: Vec<String>,
}

/// Data disk sizes a deployment may choose for one pool, in whole GiB. A fixed
/// declaration has `min_gib == max_gib`. A size of 0 runs the pool without a
/// data disk, which only a range starting at 0 allows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ComputePoolDataDiskPlan {
    /// Smallest size the deployment may choose.
    pub min_gib: u32,
    /// Largest size the deployment may choose.
    pub max_gib: u32,
    /// Size used when the deployment does not choose one.
    pub default_gib: u32,
    /// Size this deployment runs with: its choice, or the default.
    pub selected_gib: u32,
}

/// One concrete provider machine option.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ComputeMachineOption {
    /// Provider machine name.
    pub machine: String,
    /// Provider series the machine belongs to, such as `m8i` or `n2-standard`.
    pub series: String,
    /// Category the machine's series belongs to.
    pub category: InstanceFamily,
    /// How the series is shown to people choosing a machine.
    pub label: String,
    /// Machine hardware profile.
    pub profile: MachineProfile,
    /// Whether the machine exposes nested virtualization to guest VMs.
    pub nested_virtualization: bool,
    /// Local instance disk the provider reports for the machine, in bytes. Absent when the
    /// machine has none and its storage is a provider disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_storage: Option<u64>,
    /// Whether the machine can run this pool.
    pub available: bool,
    /// Why the machine cannot run this pool. Empty when `available` is true.
    pub unavailable_reasons: Vec<MachineUnavailableReason>,
    /// Whether this machine is the planner's default recommendation.
    pub recommended: bool,
    /// Whether the machine picker lists the series first: on AWS the current plain, `d` and `-flex`
    /// families of the newest generation those reach in their category and processor, their bare
    /// metal, and every GPU series; every GCP and Azure series.
    pub primary: bool,
}

/// A pool requirement a machine does not meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub enum MachineUnavailableReason {
    /// The machine's CPU architecture differs from the pool's.
    Architecture,
    /// The pool needs nested virtualization and the machine does not expose it.
    NestedVirtualization,
    /// The machine has fewer vCPUs than one workload replica needs.
    Cpu,
    /// The machine has less memory than one workload replica needs.
    Memory,
    /// The machine's local storage, or the largest disk the provider allows, is smaller
    /// than one workload replica needs.
    EphemeralStorage,
    /// The machine lacks the GPU type or count the pool needs.
    Gpu,
}

/// Failure-domain policy for a pool that hosts persistent stateful workloads when the
/// deployment does not choose one: one provider-selected domain, so the pool's machines
/// and their volumes land in the same zone.
pub fn default_persistent_failure_domains() -> FailureDomainSelection {
    FailureDomainSelection {
        spread: 1,
        selected_failure_domains: Vec::new(),
    }
}

/// Compute a deterministic deployment-time plan.
pub fn plan_compute(
    stack: &Stack,
    platform: Platform,
    selected_settings: Option<&crate::ComputeSettings>,
) -> Result<ComputePlan, ErrorData> {
    plan_compute_with_state(stack, platform, selected_settings, None)
}

/// Plan a configuration update while retaining the installed machine architecture.
/// Resource changes must not silently require a different workload image target.
pub fn plan_compute_with_state(
    stack: &Stack,
    platform: Platform,
    selected_settings: Option<&crate::ComputeSettings>,
    previous_state: Option<&StackState>,
) -> Result<ComputePlan, ErrorData> {
    plan_compute_with_room(stack, platform, selected_settings, previous_state, None)
}

/// What the cloud account can still launch, asked while pools choose their machines. The
/// planner visits pools in order, so an implementation can hold back what earlier pools
/// need before it answers for the next one.
pub trait MachineRoom {
    /// Whether `machines` of `spec` fit for the pool when it chooses automatically. An
    /// installed pool answers for the series it already runs and ignores quota.
    fn has_room(
        &self,
        pool_id: &str,
        spec: &instance_catalog::InstanceTypeSpec,
        machines: u32,
    ) -> bool;

    /// The machine a pool ends up with and the machines it launches with, whether it chose
    /// automatically or its machine was explicit. Called again with the same pool replaces
    /// the earlier answer.
    fn commit(&self, pool_id: &str, spec: &instance_catalog::InstanceTypeSpec, machines: u32);
}

/// [`plan_compute_with_state`] where automatic selection takes the first series that has
/// room for the pool's machines, per `room`.
pub fn plan_compute_with_room(
    stack: &Stack,
    platform: Platform,
    selected_settings: Option<&crate::ComputeSettings>,
    previous_state: Option<&StackState>,
    room: Option<&dyn MachineRoom>,
) -> Result<ComputePlan, ErrorData> {
    plan_compute_with_gates(
        stack,
        platform,
        selected_settings,
        previous_state,
        room,
        Some(&DaemonRoom::default()),
    )
}

/// What a caller that knows the deployment tells the planner about the daemons' room on each
/// machine ([`check_pool_daemon_room`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DaemonRoom {
    /// Inputs known to turn their gated resources on: a daemon or container behind one of them
    /// counts toward what each machine must hold. A workload behind any other gate is skipped,
    /// since it may be off.
    pub enabled_gates: HashSet<String>,
    /// Pools whose machines and counted workloads run today and stay on the pool, with the
    /// machine and machine counts each keeps (what it runs, or the choice a setup registers
    /// again). An automatic pick that lands on that machine is not moved to make room for the
    /// daemons, and a daemon rule failure on that machine and those counts is reported in
    /// [`ComputePoolPlan::warnings`] instead of `errors`. Any other machine or count is checked
    /// as a change.
    pub settled_pools: HashMap<String, ComputePoolSelection>,
}

/// [`plan_compute_with_room`] for a caller that knows the deployment's input values and
/// installed state, as [`DaemonRoom`] describes. `None` leaves the daemons' room out of the
/// plan, for a caller that knows neither and must not refuse or move what an install runs.
pub fn plan_compute_with_gates(
    stack: &Stack,
    platform: Platform,
    selected_settings: Option<&crate::ComputeSettings>,
    previous_state: Option<&StackState>,
    room: Option<&dyn MachineRoom>,
    daemon_room: Option<&DaemonRoom>,
) -> Result<ComputePlan, ErrorData> {
    let mut resolved_stack = stack.clone();
    crate::container_resources::resolve_container_resources(
        &mut resolved_stack,
        selected_settings,
    )?;
    if let Some(previous_state) = previous_state {
        crate::container_resources::retain_installed_volume_sizes(
            &mut resolved_stack,
            selected_settings,
            previous_state,
        );
    }
    let (minimum, maximum) = match platform {
        Platform::Gcp => (10, 65536),
        Platform::Azure => (1, 32767),
        _ => (1, 65536),
    };
    for (id, entry) in &resolved_stack.resources {
        let Some(storage) = entry
            .config
            .downcast_ref::<Container>()
            .and_then(|container| container.persistent_storage.as_ref())
        else {
            continue;
        };
        let size = crate::container_resources::parse_volume_size_gib(&storage.size)
            .map_err(|reason| crate::container_resources::invalid(id, "volumeSizeGib", &reason))?;
        if size < minimum || size > maximum {
            return Err(AlienError::new(
                ErrorData::ContainerResourceSelectionInvalid {
                    resource_id: id.clone(),
                    dimension: "volumeSizeGib".into(),
                    reason: format!(
                        "capacity for {platform} must be between {minimum} and {maximum} GiB"
                    ),
                },
            ));
        }
    }
    if let Some(previous_state) = previous_state {
        for (id, entry) in &resolved_stack.resources {
            let desired = entry
                .config
                .downcast_ref::<Container>()
                .and_then(|container| container.persistent_storage.as_ref());
            let previous = previous_state
                .resources
                .get(id)
                .and_then(|resource| resource.config.downcast_ref::<Container>())
                .and_then(|container| container.persistent_storage.as_ref());
            if previous.is_some() && desired.is_none() {
                return Err(crate::container_resources::invalid(
                    id,
                    "volumeSizeGib",
                    "removing installed persistent storage is unsupported",
                ));
            }
            if let (Some(desired), Some(previous)) = (desired, previous) {
                if desired.mount_path != previous.mount_path {
                    return Err(crate::container_resources::invalid(
                        id,
                        "volumeSizeGib",
                        "changing an installed persistent storage mount path is unsupported",
                    ));
                }
                let target = crate::container_resources::parse_volume_size_gib(&desired.size);
                let installed = crate::container_resources::parse_volume_size_gib(&previous.size);
                if let (Ok(target), Ok(installed)) = (target, installed) {
                    if target < installed {
                        return Err(AlienError::new(ErrorData::ContainerResourceSelectionInvalid {
                            resource_id: id.clone(), dimension: "volumeSizeGib".into(),
                            reason: format!("existing volumes cannot shrink from {installed} to {target} GiB"),
                        }));
                    }
                }
            }
        }
    }
    let stack = &resolved_stack;
    let mut groups = match daemon_room {
        Some(daemon_room) => collect_workload_groups(stack, &daemon_room.enabled_gates)?,
        None => {
            let mut groups = collect_workload_groups(stack, &HashSet::new())?;
            for group in groups.values_mut() {
                group.machine_load = PoolMachineLoad::default();
            }
            groups
        }
    };
    merge_explicit_compute_groups(stack, &mut groups)?;

    let mut pool_ids: Vec<String> = groups.keys().cloned().collect();
    pool_ids.sort();

    // Pools whose machine is explicit hold their quota before any pool chooses, whatever
    // their order.
    if let Some(room) = room {
        for pool_id in &pool_ids {
            let selected = selected_settings.and_then(|settings| settings.pools.get(pool_id));
            let declared = stack
                .resources
                .values()
                .filter_map(|entry| entry.config.downcast_ref::<crate::ComputeCluster>())
                .flat_map(|cluster| &cluster.capacity_groups)
                .find(|group| &group.group_id == pool_id)
                .and_then(|group| group.instance_type.as_deref());
            let machine = match selected {
                Some(selection) => selection.machine(),
                None => declared,
            };
            if let Some(spec) =
                machine.and_then(|machine| instance_catalog::find_instance_type(platform, machine))
            {
                let machines = selected
                    .map(ComputePoolSelection::min_size)
                    .unwrap_or_else(|| groups[pool_id].scale.default_min_size());
                room.commit(pool_id, spec, machines);
            }
        }
    }

    let mut pools = Vec::new();
    for pool_id in pool_ids {
        let mut group = groups.remove(&pool_id).expect("pool id came from map keys");
        let mut requirements = group.requirements;
        let selected = selected_settings.and_then(|settings| settings.pools.get(&pool_id));
        let declared_group = stack
            .resources
            .values()
            .filter_map(|entry| entry.config.downcast_ref::<crate::ComputeCluster>())
            .flat_map(|cluster| &cluster.capacity_groups)
            .find(|group| group.group_id == pool_id);
        let declared_machine = declared_group.and_then(|group| group.instance_type.as_deref());
        let machine_override = match selected {
            Some(selection) => selection.machine(),
            None => declared_machine,
        };
        if requirements.architecture.is_none() {
            requirements.architecture = machine_override
                .and_then(|machine| instance_catalog::find_instance_type(platform, machine))
                .map(|spec| spec.architecture)
                .or_else(|| {
                    previous_state.and_then(|state| {
                        state
                            .resources
                            .values()
                            .filter_map(|resource| {
                                resource.config.downcast_ref::<crate::ComputeCluster>()
                            })
                            .flat_map(|cluster| &cluster.capacity_groups)
                            .find(|group| group.group_id == pool_id)
                            .and_then(|group| group.instance_type.as_deref())
                            .and_then(|machine| {
                                instance_catalog::find_instance_type(platform, machine)
                            })
                            .map(|spec| spec.architecture)
                    })
                });
        }
        // The machines the workloads need, within the fleet a generated pool offers. The
        // rolling-update machine is left out: it sits empty between releases.
        let workload_machines = if group.generated {
            group
                .scale
                .default_max_size()
                .min(GENERATED_POOL_MAX_MACHINES)
        } else {
            group.scale.default_max_size()
        };
        if group.generated {
            group.scale = generated_pool_scale_policy(
                group.scale.default_min_size(),
                workload_machines + group.rolling_update_machines,
                selected.map(ComputePoolSelection::max_size),
            );
        }
        let machines = selected
            .map(ComputePoolSelection::max_size)
            .unwrap_or(workload_machines)
            .max(1);
        let mut sizing = requirements.clone();
        // A bounded fleet must fit total demand as well as its largest replica.
        sizing.max_cpu_per_container = sizing
            .max_cpu_per_container
            .max(sizing.total_cpu_at_desired / f64::from(machines));
        sizing.max_memory_per_container = sizing.max_memory_per_container.max(
            sizing
                .total_memory_bytes_at_desired
                .div_ceil(u64::from(machines)),
        );
        let pick = |sizing: &WorkloadRequirements| {
            recommended_selection(
                platform,
                sizing,
                &group.scale,
                group.requires_failure_domain,
                group.generated,
                machine_override,
                // Only a pool that chooses its machine asks for room.
                room.filter(|_| machine_override.is_none())
                    .map(|room| PoolRoom {
                        room,
                        pool_id: &pool_id,
                        machines: selected.map(ComputePoolSelection::min_size),
                    }),
            )
        };
        let mut recommended = pick(&sizing).map_err(|error| {
            AlienError::new(ErrorData::GenericError {
                message: format!("Pool '{pool_id}': {}", error.message),
            })
        })?;
        // Daemons take room on every machine. When the automatic machine cannot hold them next
        // to the containers, pick again sized for that. A machine that holds them is kept, so
        // only a pick the capacity check would refuse moves. A settled pool whose pick is the
        // machine it runs keeps it: a release that changes nothing on it does not replace its
        // machines. A settled pool that moved to make room before picks the same way again,
        // and so keeps the machine it moved to.
        let load = &group.machine_load;
        let settled = daemon_room.and_then(|daemon_room| daemon_room.settled_pools.get(&pool_id));
        let installed_machine = settled.and_then(ComputePoolSelection::machine);
        if machine_override.is_none()
            && (installed_machine.is_none() || recommended.machine() != installed_machine)
            && recommended
                .machine()
                .and_then(|machine| instance_catalog::find_instance_type(platform, machine))
                .is_some_and(|spec| !load.fits(spec, machines))
        {
            let (cpu, memory) = load.per_machine_need();
            let mut daemon_sizing = sizing.clone();
            daemon_sizing.max_cpu_per_container = daemon_sizing
                .max_cpu_per_container
                .max(cpu)
                .max(load.daemon_cpu + load.container_cpu_at_desired / f64::from(machines));
            daemon_sizing.max_memory_per_container =
                daemon_sizing.max_memory_per_container.max(memory).max(
                    load.daemon_memory_bytes
                        + load
                            .container_memory_bytes_at_desired
                            .div_ceil(u64::from(machines)),
                );
            // Without such a machine the pool keeps its pick, and the daemon room check says
            // what does not fit on it.
            if let Ok(with_daemon_room) = pick(&daemon_sizing) {
                recommended = with_daemon_room;
            }
        }
        let mut selected_choice = selected.cloned().unwrap_or_else(|| recommended.clone());
        if selected.is_none() {
            if let Some(declared_machine) = declared_machine {
                match &mut selected_choice {
                    ComputePoolSelection::Fixed { machine, .. }
                    | ComputePoolSelection::Autoscale { machine, .. } => {
                        *machine = Some(declared_machine.to_string());
                    }
                }
            }
        }
        // An omitted machine is deployment intent: let the planner choose on
        // every preparation. Only the returned plan contains the concrete type;
        // never write it back into the caller's settings as an override.
        match &mut selected_choice {
            ComputePoolSelection::Fixed { machine, .. }
            | ComputePoolSelection::Autoscale { machine, .. } => {
                if machine.is_none() {
                    *machine = recommended.machine().map(ToString::to_string);
                }
            }
        }
        if selected_choice.failure_domains().is_none() {
            if let Some(default_failure_domains) = recommended.failure_domains().cloned() {
                match &mut selected_choice {
                    ComputePoolSelection::Fixed {
                        failure_domains, ..
                    }
                    | ComputePoolSelection::Autoscale {
                        failure_domains, ..
                    } => *failure_domains = Some(default_failure_domains),
                }
            }
        }
        if let Some(room) = room {
            if let Some(spec) = selected_choice
                .machine()
                .and_then(|machine| instance_catalog::find_instance_type(platform, machine))
            {
                room.commit(&pool_id, spec, selected_choice.min_size());
            }
        }
        let mut errors = validate_compute_pool_selection(
            platform,
            &pool_id,
            &selected_choice,
            &requirements,
            &group.scale,
        );
        // Only workloads assigned to the pool give it real demand; a declared pool without
        // them carries just its machine profile.
        let mut warnings = Vec::new();
        if let Some(workload_requirements) = &group.workload_requirements {
            if let Err(message) =
                check_pool_capacity(platform, &pool_id, &selected_choice, workload_requirements)
            {
                errors.push(message);
            } else if let Err(message) =
                check_pool_daemon_room(platform, &pool_id, &selected_choice, &group.machine_load)
            {
                if settled.is_some_and(|settled| {
                    settled.machine() == selected_choice.machine()
                        && settled.min_size() == selected_choice.min_size()
                        && settled.max_size() == selected_choice.max_size()
                }) {
                    warnings.push(message);
                } else {
                    errors.push(message);
                }
            }
        }
        let selected_data_disk_gib = selected.and_then(ComputePoolSelection::data_disk_gib);
        let data_disk_choices = declared_group.and_then(crate::CapacityGroup::data_disk_choices);
        let data_disk_result = match declared_group {
            Some(group) => group.effective_data_disk_gib(selected_data_disk_gib),
            None => match selected_data_disk_gib {
                None | Some(0) => Ok(None),
                Some(size) => Err(format!(
                    "pool '{pool_id}' declares no data disk, so dataDiskGib {size} cannot be chosen"
                )),
            },
        };
        if let Err(message) = &data_disk_result {
            errors.push(message.clone());
        }
        let data_disk = data_disk_choices.map(|choices| ComputePoolDataDiskPlan {
            min_gib: choices.min,
            max_gib: choices.max,
            default_gib: choices.default,
            selected_gib: match &data_disk_result {
                Ok(size) => size.unwrap_or(0),
                Err(_) => selected_data_disk_gib.unwrap_or(choices.default),
            },
        });
        let machines = machine_options(
            platform,
            &requirements,
            group
                .workload_requirements
                .as_ref()
                .map(|workloads| (workloads, &group.machine_load)),
            selected_choice.machine(),
            recommended.machine(),
        )?;

        pools.push(ComputePoolPlan {
            pool_id,
            workloads: group.workloads,
            requirements: requirements_to_profile(&requirements),
            scale: group.scale,
            selected: selected_choice,
            recommended,
            machines,
            data_disk,
            errors,
            warnings,
        });
    }

    let mut containers: Vec<_> = stack
        .resources
        .values()
        .filter_map(|entry| entry.config.downcast_ref::<Container>())
        .filter(|container| {
            container.resource_choices.is_some() || container.persistent_storage.is_some()
        })
        .map(|container| {
            let capacity = |storage: &crate::PersistentStorage| {
                crate::container_resources::parse_volume_size_gib(&storage.size).map_err(|reason| {
                    crate::container_resources::invalid(&container.id, "volumeSizeGib", &reason)
                })
            };
            let volume_size_gib = container
                .persistent_storage
                .as_ref()
                .map(capacity)
                .transpose()?;
            let installed = previous_state
                .and_then(|state| state.resources.get(&container.id))
                .and_then(|resource| resource.config.downcast_ref::<Container>())
                .and_then(|container| container.persistent_storage.as_ref())
                .map(capacity)
                .transpose()?;
            Ok(ContainerResourcePlan {
                container_id: container.id.clone(),
                choices: container.resource_choices.clone().unwrap_or_default(),
                cpu: container.cpu.clone(),
                memory: container.memory.clone(),
                volume_size_gib,
                minimum_volume_size_gib: volume_size_gib
                    .map(|_| installed.unwrap_or(if platform == Platform::Gcp { 10 } else { 1 })),
                maximum_volume_size_gib: volume_size_gib.map(|_| {
                    if platform == Platform::Azure {
                        32767
                    } else {
                        65536
                    }
                }),
            })
        })
        .collect::<Result<Vec<_>, ErrorData>>()?;
    containers.sort_by(|a, b| a.container_id.cmp(&b.container_id));
    Ok(ComputePlan { pools, containers })
}

#[derive(Debug, Clone)]
struct PlannedGroup {
    workloads: Vec<String>,
    /// Actual allocations, excluding a declaration's minimum machine profile.
    workload_requirements: Option<WorkloadRequirements>,
    requirements: WorkloadRequirements,
    scale: CapacityGroupScalePolicy,
    requires_failure_domain: bool,
    /// No capacity group in the source declares this pool. Its scale is the
    /// planner's recommendation, not a bound the developer chose.
    generated: bool,
    /// Machines a generated pool's default max adds on top of its workloads, so a rolling
    /// update has room to start a new replica before stopping the old one.
    rolling_update_machines: u32,
    /// What every machine of the pool runs next to one container replica.
    machine_load: PoolMachineLoad,
}

/// The daemons every machine of a pool runs, with the container replicas that must share a
/// machine with them. A daemon runs one replica on every machine of its pool, so it takes
/// room on each machine rather than once from the fleet.
///
/// Only what is certain to run is counted, so the check never refuses a pool that can
/// schedule: a daemon or container behind an input gate counts only when the gate is known to
/// be on, and a container with no desired replicas places nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PoolMachineLoad {
    /// Daemons that run on every machine of the pool.
    pub daemons: Vec<String>,
    /// Containers that place replicas on the pool.
    pub containers: Vec<String>,
    /// CPU the daemons request on each machine.
    pub daemon_cpu: f64,
    /// Memory the daemons request on each machine.
    pub daemon_memory_bytes: u64,
    /// The container replica that requests the most CPU, as `(container, vCPU)`.
    pub largest_cpu_replica: Option<(String, f64)>,
    /// The container replica that requests the most memory, as `(container, bytes)`.
    pub largest_memory_replica: Option<(String, u64)>,
    /// CPU the containers request at their desired replica counts.
    pub container_cpu_at_desired: f64,
    /// Memory the containers request at their desired replica counts.
    pub container_memory_bytes_at_desired: u64,
}

impl PoolMachineLoad {
    fn add_daemon(&mut self, workload: &Workload) {
        self.daemons.push(workload.id.clone());
        self.daemon_cpu += workload.cpu;
        self.daemon_memory_bytes += workload.memory_bytes;
    }

    fn add_container(&mut self, workload: &Workload) {
        if workload.desired_replicas <= 0.0 {
            return;
        }
        self.containers.push(workload.id.clone());
        if self
            .largest_cpu_replica
            .as_ref()
            .is_none_or(|(_, cpu)| workload.cpu > *cpu)
        {
            self.largest_cpu_replica = Some((workload.id.clone(), workload.cpu));
        }
        if self
            .largest_memory_replica
            .as_ref()
            .is_none_or(|(_, memory)| workload.memory_bytes > *memory)
        {
            self.largest_memory_replica = Some((workload.id.clone(), workload.memory_bytes));
        }
        self.container_cpu_at_desired += workload.cpu * workload.desired_replicas;
        self.container_memory_bytes_at_desired +=
            (workload.memory_bytes as f64 * workload.desired_replicas) as u64;
    }

    /// CPU and memory each machine needs: its daemons plus the largest container replica.
    fn per_machine_need(&self) -> (f64, u64) {
        (
            self.daemon_cpu
                + self
                    .largest_cpu_replica
                    .as_ref()
                    .map_or(0.0, |(_, cpu)| *cpu),
            self.daemon_memory_bytes
                + self
                    .largest_memory_replica
                    .as_ref()
                    .map_or(0, |(_, memory)| *memory),
        )
    }

    /// What `machines` machines of `spec` leave for containers after their daemons.
    fn fleet_room(&self, spec: &instance_catalog::InstanceTypeSpec, machines: u32) -> (f64, u64) {
        (
            f64::from(machines) * (instance_catalog::allocatable_cpu(spec) - self.daemon_cpu),
            u64::from(machines)
                * instance_catalog::allocatable_memory_bytes(spec)
                    .saturating_sub(self.daemon_memory_bytes),
        )
    }

    /// Whether `machines` machines of `spec` hold the daemons and the containers.
    fn fits(&self, spec: &instance_catalog::InstanceTypeSpec, machines: u32) -> bool {
        if self.daemons.is_empty() {
            return true;
        }
        let (cpu, memory) = self.fleet_room(spec, machines);
        self.fits_one_machine(spec) == (true, true)
            && cpu + f64::EPSILON >= self.container_cpu_at_desired
            && memory >= self.container_memory_bytes_at_desired
    }

    /// Whether one machine of `spec` holds its daemons and the largest container replica.
    fn fits_one_machine(&self, spec: &instance_catalog::InstanceTypeSpec) -> (bool, bool) {
        if self.daemons.is_empty() {
            return (true, true);
        }
        let (cpu, memory) = self.per_machine_need();
        (
            instance_catalog::allocatable_cpu(spec) + f64::EPSILON >= cpu,
            instance_catalog::allocatable_memory_bytes(spec) >= memory,
        )
    }
}

/// Machine count up to which a setup offers choices for a pool the source does not declare.
///
/// It is not a limit: such a pool has no upper bound, and a saved choice above it widens the
/// offered range. Recommendations above it are clamped to it.
pub const GENERATED_POOL_MAX_MACHINES: u32 = 100;

/// Allowed scale for a pool that no capacity group declares.
///
/// The planner derives `default_min`/`default_max` from workload replicas, assuming one
/// container per machine. They are a recommendation, not a bound: the developer did not bound
/// the pool, a larger machine fits more containers, and replica counts change between releases
/// while the installer's saved choice stays. The installer may choose any count from the
/// workload minimum (one machine when any workload runs) upwards, fixed or autoscaling (a fixed
/// N is accepted as the autoscale range N..N). The range reaches
/// [`GENERATED_POOL_MAX_MACHINES`], or `selected_max` when the saved choice is larger, so the
/// saved choice is always inside it. Whether the choice can hold the workloads is
/// [`check_pool_capacity`]'s question.
pub fn generated_pool_scale_policy(
    default_min: u32,
    default_max: u32,
    selected_max: Option<u32>,
) -> CapacityGroupScalePolicy {
    let offered = GENERATED_POOL_MAX_MACHINES;
    let ceiling = offered.max(selected_max.unwrap_or(0));
    let default_min = default_min.min(offered);
    CapacityGroupScalePolicy::Autoscale {
        min: ComputeChoiceRange {
            min: default_min,
            max: ceiling,
            default: default_min,
        },
        max: ComputeChoiceRange {
            min: default_min.max(1),
            max: ceiling,
            default: default_max.clamp(default_min.max(1), offered),
        },
    }
}

/// Rejects a selection whose largest fleet cannot hold the workloads at their desired replica
/// counts after reserving host resources. It also checks that one replica fits;
/// arbitrary multi-replica packing can still require runtime validation.
pub fn check_pool_capacity(
    platform: Platform,
    pool_id: &str,
    selection: &ComputePoolSelection,
    requirements: &WorkloadRequirements,
) -> std::result::Result<(), String> {
    let Some(spec) = selection
        .machine()
        .and_then(|machine| instance_catalog::find_instance_type(platform, machine))
    else {
        // Machine presence and catalog membership are reported by the selection checks.
        return Ok(());
    };
    let machines = selection.max_size();
    let per_machine_cpu = instance_catalog::allocatable_cpu(spec);
    let per_machine_memory = instance_catalog::allocatable_memory_bytes(spec);
    if per_machine_cpu + f64::EPSILON < requirements.max_cpu_per_container
        || per_machine_memory < requirements.max_memory_per_container
    {
        return Err(format!(
            "Pool '{pool_id}' machine '{}' cannot fit one replica after reserving host resources",
            spec.name,
        ));
    }
    let cpu = f64::from(machines) * per_machine_cpu;
    let memory = u64::from(machines) * per_machine_memory;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if cpu + f64::EPSILON < requirements.total_cpu_at_desired
        || requirements.total_cpu_at_desired.is_nan()
        || memory < requirements.total_memory_bytes_at_desired
    {
        return Err(format!(
            "Pool '{pool_id}' is too small for its workloads: {machines} x {} has {cpu:.2} vCPU and {:.1} GiB, and the workloads request {:.2} vCPU and {:.1} GiB at their desired replica counts",
            spec.name,
            memory as f64 / GIB,
            requirements.total_cpu_at_desired,
            requirements.total_memory_bytes_at_desired as f64 / GIB,
        ));
    }
    Ok(())
}

/// Rejects a selection whose machines cannot hold the daemons in `load`, which run on every
/// machine: each machine must hold them plus the largest container replica, and the fleet must
/// hold the containers in what the daemons leave.
pub fn check_pool_daemon_room(
    platform: Platform,
    pool_id: &str,
    selection: &ComputePoolSelection,
    load: &PoolMachineLoad,
) -> std::result::Result<(), String> {
    if load.daemons.is_empty() {
        return Ok(());
    }
    let Some(spec) = selection
        .machine()
        .and_then(|machine| instance_catalog::find_instance_type(platform, machine))
    else {
        return Ok(());
    };
    let machines = selection.max_size();
    let per_machine_cpu = instance_catalog::allocatable_cpu(spec);
    let per_machine_memory = instance_catalog::allocatable_memory_bytes(spec);
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let daemons = load
        .daemons
        .iter()
        .map(|id| format!("'{id}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let (need_cpu, need_memory) = load.per_machine_need();
    if load.fits_one_machine(spec) != (true, true) {
        let replica = match (&load.largest_cpu_replica, &load.largest_memory_replica) {
            (Some((cpu_id, cpu)), Some((memory_id, memory))) if cpu_id == memory_id => format!(
                "; largest container replica '{cpu_id}': {cpu:.2} vCPU, {:.1} GiB",
                *memory as f64 / GIB
            ),
            (Some((cpu_id, cpu)), Some((memory_id, memory))) => format!(
                "; largest container replicas '{cpu_id}': {cpu:.2} vCPU, '{memory_id}': {:.1} GiB",
                *memory as f64 / GIB
            ),
            _ => String::new(),
        };
        return Err(format!(
            "Pool '{pool_id}' needs {need_cpu:.2} vCPU and {:.1} GiB on each machine (daemons {daemons}: {:.2} vCPU, {:.1} GiB{replica}) but machine type {} has {per_machine_cpu:.2} vCPU and {:.1} GiB after the system reserve. Choose a bigger machine type.",
            need_memory as f64 / GIB,
            load.daemon_cpu,
            load.daemon_memory_bytes as f64 / GIB,
            spec.name,
            per_machine_memory as f64 / GIB,
        ));
    }
    let (free_cpu, free_memory) = load.fleet_room(spec, machines);
    if free_cpu + f64::EPSILON >= load.container_cpu_at_desired
        && free_memory >= load.container_memory_bytes_at_desired
    {
        return Ok(());
    }
    Err(format!(
        "Pool '{pool_id}' is too small for its containers: {machines} x {} hold {free_cpu:.2} vCPU and {:.1} GiB after the daemons {daemons} on each machine, and the containers request {:.2} vCPU and {:.1} GiB at their desired replica counts. Add machines or choose a bigger machine type.",
        spec.name,
        free_memory as f64 / GIB,
        load.container_cpu_at_desired,
        load.container_memory_bytes_at_desired as f64 / GIB,
    ))
}

/// The workloads each pool's daemon rule counts ([`PoolMachineLoad`]), by pool id.
pub fn pool_machine_loads(
    stack: &Stack,
    enabled_gates: &HashSet<String>,
) -> Result<HashMap<String, PoolMachineLoad>, ErrorData> {
    Ok(collect_workload_groups(stack, enabled_gates)?
        .into_iter()
        .map(|(pool_id, group)| (pool_id, group.machine_load))
        .collect())
}

/// The pool a container or a cluster daemon runs on, as the planner places it. `None` for any
/// other resource and for a daemon without a cluster.
pub fn workload_pool(resource: &crate::Resource) -> Option<String> {
    if let Some(container) = resource.downcast_ref::<Container>() {
        return Some(
            container
                .pool
                .clone()
                .unwrap_or_else(|| needed_container_pool(container).to_string()),
        );
    }
    let daemon = resource.downcast_ref::<Daemon>()?;
    daemon.cluster.as_ref()?;
    Some(daemon.pool.clone().unwrap_or_else(|| "general".to_string()))
}

fn collect_workload_groups(
    stack: &Stack,
    enabled_gates: &HashSet<String>,
) -> Result<HashMap<String, PlannedGroup>, ErrorData> {
    let mut groups: HashMap<String, Vec<Workload>> = HashMap::new();
    let mut loads: HashMap<String, PoolMachineLoad> = HashMap::new();

    for entry in stack.resources.values() {
        // A gated workload counts only when its gate is known to be on: it may be turned off.
        let certain = entry
            .enabled_when
            .as_ref()
            .is_none_or(|input| enabled_gates.contains(input));
        let Some(pool) = workload_pool(&entry.config) else {
            continue;
        };
        let load = loads.entry(pool.clone()).or_default();
        let workload = if let Some(container) = entry.config.downcast_ref::<Container>() {
            let workload = Workload::from_container(container)?;
            if certain {
                load.add_container(&workload);
            }
            workload
        } else {
            let daemon = entry
                .config
                .downcast_ref::<Daemon>()
                .expect("workload_pool places only containers and daemons");
            let workload = Workload::from_daemon(daemon)?;
            if certain {
                load.add_daemon(&workload);
            }
            workload
        };
        groups.entry(pool).or_default().push(workload);
    }

    let mut planned = HashMap::new();
    for (pool_id, workloads) in groups {
        let mut machine_load = loads.remove(&pool_id).unwrap_or_default();
        machine_load.daemons.sort();
        machine_load.containers.sort();
        let requirements = aggregate_workloads(&workloads);
        let requires_failure_domain = workloads
            .iter()
            .any(|workload| workload.requires_failure_domain);
        let min_size = default_min_machines(&requirements);
        let max_size = default_max_machines(&requirements);
        // A replicated container's rolling update starts the new replica before it stops the
        // old one. A stateful container replaces in place (its volume has one owner) and a
        // daemon runs one replica per machine, so neither needs room for an extra replica.
        let rolling_update_machines = u32::from(workloads.iter().any(|w| w.starts_before_stop));
        planned.insert(
            pool_id,
            PlannedGroup {
                workloads: workloads.into_iter().map(|w| w.id).collect(),
                workload_requirements: Some(requirements.clone()),
                // Merged with any declared group below; widened in `plan_compute` if none declares it.
                scale: CapacityGroupScalePolicy::from_selected_bounds(min_size, max_size),
                requirements,
                requires_failure_domain,
                generated: true,
                rolling_update_machines,
                machine_load,
            },
        );
    }
    Ok(planned)
}

fn merge_explicit_compute_groups(
    stack: &Stack,
    groups: &mut HashMap<String, PlannedGroup>,
) -> Result<(), ErrorData> {
    for entry in stack.resources.values() {
        let Some(cluster) = entry.config.downcast_ref::<crate::ComputeCluster>() else {
            continue;
        };
        for group in &cluster.capacity_groups {
            let explicit_requirements = profile_to_requirements(
                group.profile.as_ref(),
                group.nested_virtualization.unwrap_or(false),
            );
            let scale = group.scale_policy.clone().unwrap_or_else(|| {
                CapacityGroupScalePolicy::from_selected_bounds(group.min_size, group.max_size)
            });
            groups
                .entry(group.group_id.clone())
                .and_modify(|planned| {
                    if group.instance_type.is_none() {
                        merge_requirements(&mut planned.requirements, &explicit_requirements);
                    } else {
                        // A materialized capacity group profile describes the
                        // selected machine, not additional workload demand.
                        // Merging its full CPU and memory into requirements
                        // would cause deployment package planning to size an
                        // already-sized machine a second time. Keep only the
                        // constraints that affect artifact compatibility.
                        planned.requirements.architecture = planned
                            .requirements
                            .architecture
                            .or(explicit_requirements.architecture);
                        planned.requirements.nested_virt |= explicit_requirements.nested_virt;
                    }
                    planned.scale = merge_scale_policy(&planned.scale, &scale);
                    planned.generated = false;
                })
                .or_insert_with(|| PlannedGroup {
                    workloads: Vec::new(),
                    workload_requirements: None,
                    scale,
                    requirements: explicit_requirements,
                    requires_failure_domain: false,
                    generated: false,
                    rolling_update_machines: 0,
                    machine_load: PoolMachineLoad::default(),
                });
        }
    }
    Ok(())
}

/// The room a pool that chooses its machine asks, with the machines it launches with when
/// the installer chose a count.
struct PoolRoom<'a> {
    room: &'a dyn MachineRoom,
    pool_id: &'a str,
    machines: Option<u32>,
}

fn recommended_selection(
    platform: Platform,
    requirements: &WorkloadRequirements,
    scale: &CapacityGroupScalePolicy,
    requires_failure_domain: bool,
    generated: bool,
    machine_override: Option<&str>,
    room: Option<PoolRoom>,
) -> Result<ComputePoolSelection, ErrorData> {
    let machine = match platform {
        Platform::Aws | Platform::Gcp | Platform::Azure => Some(
            match match room {
                Some(pool_room) => {
                    // The machines the pool launches with: the installer's choice when it
                    // made one, the release's default otherwise.
                    let launch_machines = pool_room
                        .machines
                        .unwrap_or(match scale {
                            CapacityGroupScalePolicy::Fixed { machines } => machines.default,
                            CapacityGroupScalePolicy::Autoscale { min, .. } => min.default,
                        })
                        .max(1);
                    instance_catalog::select_instance_type_with_room(
                        platform,
                        requirements,
                        launch_machines,
                        &|spec, machines| {
                            pool_room.room.has_room(pool_room.pool_id, spec, machines)
                        },
                    )
                }
                None => instance_catalog::select_instance_type(platform, requirements),
            } {
                Ok(selection) => selection.instance_type.to_string(),
                Err(message) => {
                    // Automatic recommendations add headroom. A valid explicit
                    // machine remains usable even when no catalog entry can
                    // provide that extra headroom.
                    let fallback = machine_override
                        .and_then(|machine| instance_catalog::find_instance_type(platform, machine))
                        .filter(|spec| {
                            instance_satisfies(
                                spec,
                                requirements,
                                requirements.architecture.unwrap_or(spec.architecture),
                            )
                        });
                    fallback.map(|spec| spec.name.to_string()).ok_or_else(|| {
                        AlienError::new(ErrorData::GenericError {
                            message: format!("Failed to select {platform} machine: {message}"),
                        })
                    })?
                }
            },
        ),
        Platform::Local | Platform::Kubernetes | Platform::Machines | Platform::Test => None,
    };

    let failure_domains = (requires_failure_domain
        && matches!(platform, Platform::Aws | Platform::Gcp | Platform::Azure))
    .then(default_persistent_failure_domains);

    match scale {
        CapacityGroupScalePolicy::Fixed { machines } => Ok(ComputePoolSelection::Fixed {
            machines: machines.default.max(1),
            machine,
            failure_domains,
            data_disk_gib: None,
        }),
        // Workloads that never scale need no autoscaling fleet, even where any mode is allowed.
        CapacityGroupScalePolicy::Autoscale { min, max }
            if generated && min.default == max.default =>
        {
            Ok(ComputePoolSelection::Fixed {
                machines: min.default.max(1),
                machine,
                failure_domains,
                data_disk_gib: None,
            })
        }
        CapacityGroupScalePolicy::Autoscale { min, max } => Ok(ComputePoolSelection::Autoscale {
            min: min.default,
            max: max.default.max(min.default),
            machine,
            failure_domains,
            data_disk_gib: None,
        }),
    }
}

/// Validate one selected compute pool against platform machine requirements and
/// source-declared scale bounds.
pub fn validate_compute_pool_selection(
    platform: Platform,
    pool_id: &str,
    selection: &ComputePoolSelection,
    requirements: &WorkloadRequirements,
    scale: &CapacityGroupScalePolicy,
) -> Vec<String> {
    let mut errors = Vec::new();
    if let Err(message) = selection.validate() {
        errors.push(message);
    }
    if let Err(message) = validate_selection_against_scale(selection, scale) {
        errors.push(format!("Pool '{pool_id}' {message}"));
    }
    if matches!(platform, Platform::Aws | Platform::Gcp | Platform::Azure) {
        match selection.machine() {
            Some(machine) => match instance_catalog::find_instance_type(platform, machine) {
                Some(spec) => {
                    let architecture = requirements.architecture.unwrap_or(spec.architecture);
                    if !instance_satisfies(spec, requirements, architecture) {
                        errors.push(format!(
                            "{} machine '{}' does not satisfy pool '{}' requirements",
                            platform, machine, pool_id
                        ));
                    }
                }
                None => errors.push(format!(
                    "Unknown {} machine '{}' for pool '{}'",
                    platform, machine, pool_id
                )),
            },
            None => errors.push(format!(
                "Pool '{}' requires a provider machine on {}",
                pool_id, platform
            )),
        }
    }
    errors
}

/// Convert a capacity group declaration into planner requirements.
pub fn capacity_group_requirements(group: &CapacityGroup) -> WorkloadRequirements {
    profile_to_requirements(
        group.profile.as_ref(),
        group.nested_virtualization.unwrap_or(false),
    )
}

fn machine_options(
    platform: Platform,
    requirements: &WorkloadRequirements,
    workload_requirements: Option<(&WorkloadRequirements, &PoolMachineLoad)>,
    selected_machine: Option<&str>,
    recommended_machine: Option<&str>,
) -> Result<Vec<ComputeMachineOption>, ErrorData> {
    if !matches!(platform, Platform::Aws | Platform::Gcp | Platform::Azure) {
        return Ok(Vec::new());
    }
    let resolved_architecture = requirements
        .architecture
        .or_else(|| {
            selected_machine.and_then(|machine| {
                instance_catalog::find_instance_type(platform, machine)
                    .map(|spec| spec.architecture)
            })
        })
        .or_else(|| {
            recommended_machine
                .and_then(|machine| instance_catalog::find_instance_type(platform, machine))
                .map(|spec| spec.architecture)
        })
        .ok_or_else(|| {
            AlienError::new(ErrorData::GenericError {
                message: format!("Selected {platform} machine has no CPU architecture"),
            })
        })?;

    Ok(instance_catalog::catalog_for_platform(platform)
        .into_iter()
        .map(|spec| {
            let unavailable_reasons = unavailable_reasons(
                spec,
                requirements,
                resolved_architecture,
                match workload_requirements {
                    Some((workloads, load)) => Fit::OneReplica(workloads, load),
                    None => Fit::Hardware,
                },
            );
            ComputeMachineOption {
                machine: spec.name.to_string(),
                series: spec.series.to_string(),
                category: spec.family,
                label: spec.label.to_string(),
                profile: spec
                    .to_machine_profile_for_storage(requirements.max_ephemeral_storage_bytes),
                nested_virtualization: spec.is_nested_virt_capable(),
                local_storage: (spec.local_disk_bytes > 0).then_some(spec.local_disk_bytes),
                available: unavailable_reasons.is_empty(),
                unavailable_reasons,
                recommended: Some(spec.name) == recommended_machine
                    || Some(spec.name) == selected_machine,
                primary: spec.primary,
            }
        })
        .collect())
}

fn instance_satisfies(
    spec: &instance_catalog::InstanceTypeSpec,
    requirements: &WorkloadRequirements,
    resolved_architecture: Architecture,
) -> bool {
    unavailable_reasons(spec, requirements, resolved_architecture, Fit::Hardware).is_empty()
}

/// How `unavailable_reasons` compares a replica's CPU and memory with a machine.
#[derive(Clone, Copy)]
enum Fit<'a> {
    /// Against the machine's hardware totals: what selection validation has always accepted,
    /// so an explicit choice that validated before still does.
    Hardware,
    /// Also against what is left after the host reserve for one replica of the pool's
    /// workloads, next to the daemons every machine runs, as the pool capacity check does. A
    /// pool without workloads carries only its machine profile, which describes the machine
    /// itself, so it uses `Hardware`.
    OneReplica(&'a WorkloadRequirements, &'a PoolMachineLoad),
}

/// Every pool requirement `spec` fails, in a fixed order. The fit rule behind both the
/// machine list and selection validation.
fn unavailable_reasons(
    spec: &instance_catalog::InstanceTypeSpec,
    requirements: &WorkloadRequirements,
    resolved_architecture: Architecture,
    fit: Fit<'_>,
) -> Vec<MachineUnavailableReason> {
    let mut reasons = Vec::new();
    if spec.architecture != resolved_architecture {
        reasons.push(MachineUnavailableReason::Architecture);
    }
    if requirements.nested_virt && !spec.is_nested_virt_capable() {
        reasons.push(MachineUnavailableReason::NestedVirtualization);
    }
    let mut cpu_fits = spec.vcpu >= requirements.max_cpu_per_container.ceil() as u32;
    let mut memory_fits = spec.memory_bytes >= requirements.max_memory_per_container;
    if let Fit::OneReplica(workloads, load) = fit {
        cpu_fits &= instance_catalog::allocatable_cpu(spec) + f64::EPSILON
            >= workloads.max_cpu_per_container;
        memory_fits &=
            instance_catalog::allocatable_memory_bytes(spec) >= workloads.max_memory_per_container;
        let (daemon_cpu_fits, daemon_memory_fits) = load.fits_one_machine(spec);
        cpu_fits &= daemon_cpu_fits;
        memory_fits &= daemon_memory_fits;
    }
    if !cpu_fits {
        reasons.push(MachineUnavailableReason::Cpu);
    }
    if !memory_fits {
        reasons.push(MachineUnavailableReason::Memory);
    }
    let storage_fits = if spec.has_configurable_ephemeral_storage() {
        crate::instance_catalog::max_configurable_ephemeral_storage_bytes(spec.platform)
            .is_some_and(|max| requirements.max_ephemeral_storage_bytes <= max)
    } else {
        spec.ephemeral_storage_bytes >= requirements.max_ephemeral_storage_bytes
    };
    if !storage_fits {
        reasons.push(MachineUnavailableReason::EphemeralStorage);
    }
    let gpu_fits = match (&requirements.gpu, spec.gpu) {
        (Some(required), Some(actual)) => {
            (required.gpu_type == "any" || required.gpu_type == actual.gpu_type)
                && actual.count >= required.count
        }
        (Some(_), None) => false,
        (None, _) => true,
    };
    if !gpu_fits {
        reasons.push(MachineUnavailableReason::Gpu);
    }
    reasons
}

#[derive(Debug, Clone)]
struct Workload {
    id: String,
    cpu: f64,
    memory_bytes: u64,
    desired_replicas: f64,
    max_replicas: f64,
    ephemeral_storage_bytes: u64,
    gpu: Option<GpuSpec>,
    requires_failure_domain: bool,
    /// A rolling update starts a new replica before it stops an old one.
    starts_before_stop: bool,
}

impl Workload {
    fn from_container(container: &Container) -> Result<Self, ErrorData> {
        let cpu = parse_cpu(&container.id, &container.cpu)?;
        let memory_bytes = parse_memory(&container.id, &container.memory)?;
        let desired_replicas = container
            .autoscaling
            .as_ref()
            .map(|a| a.desired)
            .or(container.replicas)
            .unwrap_or(1) as f64;
        let max_replicas = container
            .autoscaling
            .as_ref()
            .map(|a| a.max)
            .or(container.replicas)
            .unwrap_or(1) as f64;
        let ephemeral_storage_bytes = container
            .ephemeral_storage
            .as_deref()
            .map(instance_catalog::parse_memory_bytes)
            .transpose()
            .map_err(|message| {
                AlienError::new(ErrorData::GenericError {
                    message: format!(
                        "Failed to parse ephemeral storage for '{}': {message}",
                        container.id
                    ),
                })
            })?
            .unwrap_or(0);

        Ok(Self {
            id: container.id.clone(),
            cpu,
            memory_bytes,
            desired_replicas,
            max_replicas,
            ephemeral_storage_bytes,
            gpu: container.gpu.as_ref().map(|gpu| GpuSpec {
                gpu_type: gpu.gpu_type.clone(),
                count: gpu.count,
            }),
            requires_failure_domain: container.stateful && container.persistent_storage.is_some(),
            starts_before_stop: !container.stateful,
        })
    }

    fn from_daemon(daemon: &Daemon) -> Result<Self, ErrorData> {
        Ok(Self {
            id: daemon.id.clone(),
            cpu: parse_cpu(&daemon.id, &daemon.cpu)?,
            memory_bytes: parse_memory(&daemon.id, &daemon.memory)?,
            desired_replicas: 1.0,
            max_replicas: 1.0,
            ephemeral_storage_bytes: 0,
            gpu: None,
            requires_failure_domain: false,
            starts_before_stop: false,
        })
    }
}

fn parse_cpu(resource_id: &str, spec: &ResourceSpec) -> Result<f64, ErrorData> {
    instance_catalog::parse_cpu(&spec.desired).map_err(|message| {
        AlienError::new(ErrorData::GenericError {
            message: format!(
                "Failed to parse CPU requirement '{}' for '{}': {message}",
                spec.desired, resource_id
            ),
        })
    })
}

fn parse_memory(resource_id: &str, spec: &ResourceSpec) -> Result<u64, ErrorData> {
    instance_catalog::parse_memory_bytes(&spec.desired).map_err(|message| {
        AlienError::new(ErrorData::GenericError {
            message: format!(
                "Failed to parse memory requirement '{}' for '{}': {message}",
                spec.desired, resource_id
            ),
        })
    })
}

fn aggregate_workloads(workloads: &[Workload]) -> WorkloadRequirements {
    let mut requirements = default_requirements();
    requirements.total_cpu_at_desired = 0.0;
    requirements.total_memory_bytes_at_desired = 0;
    requirements.total_cpu_at_max = 0.0;
    requirements.total_memory_bytes_at_max = 0;
    requirements.max_cpu_per_container = 0.0;
    requirements.max_memory_per_container = 0;
    requirements.max_ephemeral_storage_bytes = 0;
    requirements.gpu = None;

    for workload in workloads {
        requirements.total_cpu_at_desired += workload.cpu * workload.desired_replicas;
        requirements.total_cpu_at_max += workload.cpu * workload.max_replicas;
        requirements.total_memory_bytes_at_desired +=
            (workload.memory_bytes as f64 * workload.desired_replicas) as u64;
        requirements.total_memory_bytes_at_max +=
            (workload.memory_bytes as f64 * workload.max_replicas) as u64;
        requirements.max_cpu_per_container = requirements.max_cpu_per_container.max(workload.cpu);
        requirements.max_memory_per_container = requirements
            .max_memory_per_container
            .max(workload.memory_bytes);
        requirements.max_ephemeral_storage_bytes = requirements
            .max_ephemeral_storage_bytes
            .max(workload.ephemeral_storage_bytes);
        if requirements.gpu.is_none() {
            requirements.gpu = workload.gpu.clone();
        }
    }
    requirements
}

fn default_requirements() -> WorkloadRequirements {
    WorkloadRequirements {
        total_cpu_at_desired: 1.0,
        total_memory_bytes_at_desired: 2 * 1024 * 1024 * 1024,
        total_cpu_at_max: 1.0,
        total_memory_bytes_at_max: 2 * 1024 * 1024 * 1024,
        max_cpu_per_container: 1.0,
        max_memory_per_container: 2 * 1024 * 1024 * 1024,
        max_ephemeral_storage_bytes: 0,
        gpu: None,
        architecture: None,
        nested_virt: false,
    }
}

fn profile_to_requirements(
    profile: Option<&MachineProfile>,
    nested_virt: bool,
) -> WorkloadRequirements {
    let Some(profile) = profile else {
        return WorkloadRequirements {
            nested_virt,
            ..default_requirements()
        };
    };
    let cpu = instance_catalog::parse_cpu(&profile.cpu).unwrap_or(1.0);
    WorkloadRequirements {
        total_cpu_at_desired: cpu,
        total_memory_bytes_at_desired: profile.memory_bytes,
        total_cpu_at_max: cpu,
        total_memory_bytes_at_max: profile.memory_bytes,
        max_cpu_per_container: cpu,
        max_memory_per_container: profile.memory_bytes,
        max_ephemeral_storage_bytes: profile.ephemeral_storage_bytes,
        gpu: profile.gpu.clone(),
        architecture: profile.architecture,
        nested_virt,
    }
}

fn merge_requirements(existing: &mut WorkloadRequirements, declared: &WorkloadRequirements) {
    existing.total_cpu_at_desired = existing
        .total_cpu_at_desired
        .max(declared.total_cpu_at_desired);
    existing.total_memory_bytes_at_desired = existing
        .total_memory_bytes_at_desired
        .max(declared.total_memory_bytes_at_desired);
    existing.total_cpu_at_max = existing.total_cpu_at_max.max(declared.total_cpu_at_max);
    existing.total_memory_bytes_at_max = existing
        .total_memory_bytes_at_max
        .max(declared.total_memory_bytes_at_max);
    existing.max_cpu_per_container = existing
        .max_cpu_per_container
        .max(declared.max_cpu_per_container);
    existing.max_memory_per_container = existing
        .max_memory_per_container
        .max(declared.max_memory_per_container);
    existing.max_ephemeral_storage_bytes = existing
        .max_ephemeral_storage_bytes
        .max(declared.max_ephemeral_storage_bytes);
    if existing.gpu.is_none() {
        existing.gpu = declared.gpu.clone();
    }
    existing.nested_virt |= declared.nested_virt;
    if existing.architecture.is_none() {
        existing.architecture = declared.architecture;
    }
}

fn requirements_to_profile(requirements: &WorkloadRequirements) -> MachineProfile {
    MachineProfile {
        cpu: requirements.max_cpu_per_container.to_string(),
        memory_bytes: requirements.max_memory_per_container,
        ephemeral_storage_bytes: requirements.max_ephemeral_storage_bytes,
        architecture: requirements.architecture,
        gpu: requirements.gpu.clone(),
        data_disk: None,
    }
}

fn merge_scale_policy(
    existing: &CapacityGroupScalePolicy,
    declared: &CapacityGroupScalePolicy,
) -> CapacityGroupScalePolicy {
    match (existing, declared) {
        (
            CapacityGroupScalePolicy::Fixed {
                machines: existing_machines,
            },
            CapacityGroupScalePolicy::Fixed {
                machines: declared_machines,
            },
        ) => CapacityGroupScalePolicy::Fixed {
            machines: merge_choice_range(existing_machines, declared_machines),
        },
        (_, declared) => declared.clone(),
    }
}

fn merge_choice_range(
    existing: &ComputeChoiceRange,
    declared: &ComputeChoiceRange,
) -> ComputeChoiceRange {
    ComputeChoiceRange {
        min: existing.min.max(declared.min),
        max: existing.max.max(declared.max),
        default: declared.default,
    }
}

fn validate_selection_against_scale(
    selection: &ComputePoolSelection,
    scale: &CapacityGroupScalePolicy,
) -> std::result::Result<(), String> {
    // A fixed pool of N machines and an autoscaling pool bounded to N..N run the same
    // fleet, so either form is accepted wherever the other one is.
    match (selection, scale) {
        (
            ComputePoolSelection::Fixed { machines, .. },
            CapacityGroupScalePolicy::Fixed { machines: allowed },
        ) => check_machine_count("fixed machine count", *machines, allowed.min, allowed.max),
        (
            ComputePoolSelection::Autoscale { min, max, .. },
            CapacityGroupScalePolicy::Autoscale {
                min: allowed_min,
                max: allowed_max,
            },
        ) => {
            check_machine_count("autoscale minimum", *min, allowed_min.min, allowed_min.max)?;
            check_machine_count("autoscale maximum", *max, allowed_max.min, allowed_max.max)
        }
        (
            ComputePoolSelection::Fixed { machines, .. },
            CapacityGroupScalePolicy::Autoscale {
                min: allowed_min,
                max: allowed_max,
            },
        ) => {
            let lowest = allowed_min.min.max(allowed_max.min);
            let highest = allowed_min.max.min(allowed_max.max);
            if lowest > highest {
                return Err(format!(
                    "must use autoscale mode (minimum {}-{}, maximum {}-{})",
                    allowed_min.min, allowed_min.max, allowed_max.min, allowed_max.max
                ));
            }
            check_machine_count("fixed machine count", *machines, lowest, highest)
        }
        (
            ComputePoolSelection::Autoscale { min, max, .. },
            CapacityGroupScalePolicy::Fixed { machines: allowed },
        ) => {
            if min != max {
                return Err(format!(
                    "must use fixed mode with {}-{} machines; autoscale {min}-{max} is not allowed",
                    allowed.min, allowed.max
                ));
            }
            check_machine_count("machine count", *min, allowed.min, allowed.max)
        }
    }
}

fn check_machine_count(
    label: &str,
    value: u32,
    lowest: u32,
    highest: u32,
) -> std::result::Result<(), String> {
    if (lowest..=highest).contains(&value) {
        Ok(())
    } else {
        Err(format!(
            "{label} {value} is outside the allowed range {lowest}-{highest}"
        ))
    }
}

fn needed_container_pool(container: &Container) -> &'static str {
    if container.stateful && container.persistent_storage.is_some() {
        return "stateful";
    }
    if container.gpu.is_some() {
        return "gpu";
    }
    if let Some(storage) = &container.ephemeral_storage {
        if instance_catalog::parse_memory_bytes(storage).unwrap_or(0) > 200 * 1024 * 1024 * 1024 {
            return "storage";
        }
    }
    "general"
}

fn default_min_machines(requirements: &WorkloadRequirements) -> u32 {
    if requirements.total_cpu_at_desired > 0.0 || requirements.total_memory_bytes_at_desired > 0 {
        1
    } else {
        0
    }
}

fn default_max_machines(requirements: &WorkloadRequirements) -> u32 {
    let min = default_min_machines(requirements);
    let by_cpu =
        (requirements.total_cpu_at_max / requirements.max_cpu_per_container.max(1.0)).ceil() as u32;
    let by_mem = requirements
        .total_memory_bytes_at_max
        .div_ceil(requirements.max_memory_per_container.max(1)) as u32;
    min.max(by_cpu).max(by_mem).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        instance_catalog::Architecture, CapacityGroup, CapacityGroupScalePolicy,
        ComputeChoiceRange, ComputeCluster, ComputeSettings, ContainerCode, DaemonCode, Resource,
        ResourceEntry, ResourceLifecycle, Stack, Storage, Worker, WorkerCode,
    };

    #[test]
    fn deployment_resources_drive_machine_planning_on_every_cloud() {
        let mut stack = stack_with_container();
        let container = stack
            .resources
            .get_mut("api")
            .unwrap()
            .config
            .downcast_mut::<Container>()
            .unwrap();
        container.resource_choices = Some(crate::ContainerResourceChoices {
            cpu: Some(crate::ResourceChoiceRange {
                min: "0.5".into(),
                max: "8".into(),
                default: "2".into(),
            }),
            memory: Some(crate::ResourceChoiceRange {
                min: "512Mi".into(),
                max: "16Gi".into(),
                default: "4Gi".into(),
            }),
        });
        let settings: ComputeSettings = serde_json::from_value(serde_json::json!({
            "pools": { "general": { "mode": "fixed", "machines": 1 } },
            "containers": { "api": { "cpu": 8, "memory": "16Gi" } }
        }))
        .unwrap();
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let default_plan = plan_compute(&stack, platform, None).unwrap();
            let selected_plan = plan_compute(&stack, platform, Some(&settings)).unwrap();
            let pool = &selected_plan.pools[0];
            assert!(pool.errors.is_empty(), "{platform}: {:?}", pool.errors);
            assert_eq!(pool.requirements.cpu, "8");
            assert_eq!(pool.requirements.memory_bytes, 16 * 1024 * 1024 * 1024);
            assert_ne!(
                pool.selected.machine(),
                default_plan.pools[0].selected.machine()
            );
            assert_eq!(selected_plan.containers[0].cpu.min, "8");
            assert_eq!(selected_plan.containers[0].memory.desired, "16Gi");
            assert_eq!(pool.selected.min_size(), 1);
            assert_eq!(pool.selected.max_size(), 1);
        }
        assert_eq!(
            settings.pools["general"].machine(),
            None,
            "resolving a plan must preserve automatic machine intent"
        );
        let original = stack.resources["api"]
            .config
            .downcast_ref::<Container>()
            .unwrap();
        assert_eq!(
            original.cpu.desired, "2",
            "planning must not mutate release defaults"
        );
    }

    #[test]
    fn explicit_machine_can_fit_a_low_cpu_high_memory_workload() {
        let mut stack = stack_with_container();
        let container = stack
            .resources
            .get_mut("api")
            .unwrap()
            .config
            .downcast_mut::<Container>()
            .unwrap();
        container.cpu = ResourceSpec {
            min: "0.5".into(),
            desired: "0.5".into(),
        };
        container.memory = ResourceSpec {
            min: "8Gi".into(),
            desired: "8Gi".into(),
        };
        let settings: ComputeSettings = serde_json::from_value(serde_json::json!({
            "pools": {"general":{"mode":"fixed","machines":1,"machine":"n2-standard-4"}}
        }))
        .unwrap();
        let plan = plan_compute(&stack, Platform::Gcp, Some(&settings)).unwrap();
        assert!(
            plan.pools[0].errors.is_empty(),
            "{:?}",
            plan.pools[0].errors
        );
        assert_eq!(plan.pools[0].selected.machine(), Some("n2-standard-4"));
    }

    #[test]
    fn pin_must_leave_host_capacity_for_one_replica() {
        let mut stack = stack_with_container();
        stack
            .resources
            .get_mut("api")
            .unwrap()
            .config
            .downcast_mut::<Container>()
            .unwrap()
            .cpu = ResourceSpec {
            min: "4".into(),
            desired: "4".into(),
        };
        let settings: ComputeSettings = serde_json::from_value(serde_json::json!({
            "pools":{"general":{"mode":"fixed","machines":1,"machine":"t3.xlarge"}}
        }))
        .unwrap();
        let plan = plan_compute(&stack, Platform::Aws, Some(&settings)).unwrap();
        assert!(
            plan.pools[0]
                .errors
                .iter()
                .any(|error| error.contains("host resources")),
            "{:?}",
            plan.pools[0].errors
        );
    }

    #[test]
    fn valid_pin_does_not_require_automatic_recommendation_headroom() {
        let machine = instance_catalog::catalog_for_platform(Platform::Gcp)
            .into_iter()
            .max_by_key(|machine| machine.memory_bytes)
            .unwrap();
        let mut stack = stack_with_container();
        let container = stack
            .resources
            .get_mut("api")
            .unwrap()
            .config
            .downcast_mut::<Container>()
            .unwrap();
        container.cpu = ResourceSpec {
            min: "0.5".into(),
            desired: "0.5".into(),
        };
        let memory = instance_catalog::allocatable_memory_bytes(machine).to_string();
        container.memory = ResourceSpec {
            min: memory.clone(),
            desired: memory,
        };
        assert!(plan_compute(&stack, Platform::Gcp, None).is_err());
        let settings: ComputeSettings = serde_json::from_value(serde_json::json!({
            "pools":{"general":{"mode":"fixed","machines":1,"machine":machine.name}}
        }))
        .unwrap();
        let plan = plan_compute(&stack, Platform::Gcp, Some(&settings)).unwrap();
        assert!(
            plan.pools[0].errors.is_empty(),
            "{:?}",
            plan.pools[0].errors
        );
        assert_eq!(plan.pools[0].selected.machine(), Some(machine.name));
    }

    #[test]
    fn invalid_deployment_resources_fail_before_capacity_planning() {
        let mut stack = stack_with_container();
        stack
            .resources
            .get_mut("api")
            .unwrap()
            .config
            .downcast_mut::<Container>()
            .unwrap()
            .resource_choices = Some(crate::ContainerResourceChoices {
            cpu: Some(crate::ResourceChoiceRange {
                min: "0.5".into(),
                max: "4".into(),
                default: "2".into(),
            }),
            memory: Some(crate::ResourceChoiceRange {
                min: "512Mi".into(),
                max: "8Gi".into(),
                default: "4Gi".into(),
            }),
        });
        for selection in [
            serde_json::json!({"api":{"cpu": 0}}),
            serde_json::json!({"api":{"cpu": 5}}),
            serde_json::json!({"api":{"memory": "16Gi"}}),
            serde_json::json!({"api":{"memory": "NaNGi"}}),
            serde_json::json!({"api":{"memory": "-1Gi"}}),
            serde_json::json!({"missing":{"cpu": 1}}),
        ] {
            let settings: ComputeSettings =
                serde_json::from_value(serde_json::json!({"containers": selection})).unwrap();
            let error = plan_compute(&stack, Platform::Aws, Some(&settings)).unwrap_err();
            assert_eq!(error.code, "CONTAINER_RESOURCE_SELECTION_INVALID");
        }
    }

    #[test]
    fn deployment_volume_selection_is_applied_without_changing_release_defaults() {
        let mut release = stack_with_container();
        release
            .resources
            .get_mut("api")
            .unwrap()
            .config
            .downcast_mut::<Container>()
            .unwrap()
            .persistent_storage = Some(crate::PersistentStorage {
            size: "20Gi".into(),
            mount_path: "/data".into(),
            backups: crate::VolumeBackups::default(),
            encryption_key: None,
        });
        let settings: ComputeSettings = serde_json::from_value(serde_json::json!({
            "containers": {"api": {"volumeSizeGib": 40}}
        }))
        .unwrap();
        let mut deployment = release.clone();
        crate::container_resources::resolve_container_resources(&mut deployment, Some(&settings))
            .unwrap();
        let volume = |stack: &Stack| {
            stack.resources["api"]
                .config
                .downcast_ref::<Container>()
                .unwrap()
                .persistent_storage
                .as_ref()
                .unwrap()
                .size
                .clone()
        };
        assert_eq!(volume(&deployment), "40Gi");
        assert_eq!(volume(&release), "20Gi");
        let mut equivalent = release.clone();
        equivalent
            .resources
            .get_mut("api")
            .unwrap()
            .config
            .downcast_mut::<Container>()
            .unwrap()
            .persistent_storage
            .as_mut()
            .unwrap()
            .size = "1Ti".into();
        let same_capacity: ComputeSettings = serde_json::from_value(serde_json::json!({
            "containers": {"api": {"volumeSizeGib": 1024}}
        }))
        .unwrap();
        crate::container_resources::resolve_container_resources(
            &mut equivalent,
            Some(&same_capacity),
        )
        .unwrap();
        assert_eq!(
            volume(&equivalent),
            "1Ti",
            "equivalent selections preserve PVC quantities"
        );
        crate::container_resources::resolve_container_resources(&mut deployment, Some(&settings))
            .unwrap();
        assert_eq!(volume(&deployment), "40Gi");
        let smaller_initial: ComputeSettings = serde_json::from_value(serde_json::json!({
            "containers": {"api": {"volumeSizeGib": 10}}
        }))
        .unwrap();
        crate::container_resources::resolve_container_resources(
            &mut release.clone(),
            Some(&smaller_initial),
        )
        .unwrap();
        let mut installed = StackState::new(Platform::Aws);
        installed.resources.insert(
            "api".into(),
            crate::StackResourceState::new_pending(
                "Container".into(),
                deployment.resources["api"].config.clone(),
                None,
                vec![],
            ),
        );
        let shrinking: ComputeSettings = serde_json::from_value(serde_json::json!({
            "containers": {"api": {"volumeSizeGib": 30}}
        }))
        .unwrap();
        let error =
            plan_compute_with_state(&release, Platform::Aws, Some(&shrinking), Some(&installed))
                .unwrap_err();
        assert_eq!(error.code, "CONTAINER_RESOURCE_SELECTION_INVALID");
        assert!(error.to_string().contains("cannot shrink from 40 to 30"));
        let imported: ComputeSettings = serde_json::from_value(serde_json::json!({
            "containers": {"api": {"volumeSizeGib": "40"}}
        }))
        .unwrap();
        assert_eq!(imported.containers["api"].volume_size_gib, Some(40));
        for value in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("4294967296"),
        ] {
            assert!(
                serde_json::from_value::<ComputeSettings>(serde_json::json!({
                    "containers": {"api": {"volumeSizeGib": value}}
                }))
                .is_err()
            );
        }
        for (platform, size) in [(Platform::Gcp, 9), (Platform::Azure, 32768)] {
            let invalid: ComputeSettings = serde_json::from_value(serde_json::json!({
                "containers": {"api": {"volumeSizeGib": size}}
            }))
            .unwrap();
            let error = plan_compute(&release, platform, Some(&invalid)).unwrap_err();
            assert_eq!(error.code, "CONTAINER_RESOURCE_SELECTION_INVALID");
            assert!(error.to_string().contains("must be between"));
        }
        for size in [0, 65537] {
            let invalid: ComputeSettings = serde_json::from_value(serde_json::json!({
                "containers": {"api": {"volumeSizeGib": size}}
            }))
            .unwrap();
            assert_eq!(
                crate::container_resources::resolve_container_resources(
                    &mut release.clone(),
                    Some(&invalid)
                )
                .unwrap_err()
                .code,
                "CONTAINER_RESOURCE_SELECTION_INVALID"
            );
        }
        assert_eq!(
            crate::container_resources::resolve_container_resources(
                &mut stack_with_container(),
                Some(&settings)
            )
            .unwrap_err()
            .code,
            "CONTAINER_RESOURCE_SELECTION_INVALID"
        );
    }

    fn stack_with_volume(size: &str) -> Stack {
        let mut stack = stack_with_container();
        stack
            .resources
            .get_mut("api")
            .unwrap()
            .config
            .downcast_mut::<Container>()
            .unwrap()
            .persistent_storage = Some(crate::PersistentStorage {
            size: size.into(),
            mount_path: "/data".into(),
            backups: crate::VolumeBackups::default(),
            encryption_key: None,
        });
        stack
    }

    fn installed_with_volume(platform: Platform, size: &str) -> StackState {
        let mut installed = StackState::new(platform);
        installed.resources.insert(
            "api".into(),
            crate::StackResourceState::new_pending(
                "Container".into(),
                stack_with_volume(size).resources["api"].config.clone(),
                None,
                vec![],
            ),
        );
        installed
    }

    fn api_volume(plan: &ComputePlan) -> (Option<u32>, Option<u32>) {
        let api = plan
            .containers
            .iter()
            .find(|container| container.container_id == "api")
            .expect("api is planned");
        (api.volume_size_gib, api.minimum_volume_size_gib)
    }

    /// A release that lowers its default volume size must not turn into a shrink of every
    /// installed deployment that never chose a size: they keep their installed volumes. A
    /// larger default still grows them.
    #[test]
    fn a_lower_release_default_keeps_installed_volumes_without_a_selection() {
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let installed = installed_with_volume(platform, "30Gi");
            let plan = plan_compute_with_state(
                &stack_with_volume("20Gi"),
                platform,
                None,
                Some(&installed),
            )
            .expect("a lower release default keeps the installed volume");
            assert_eq!(api_volume(&plan), (Some(30), Some(30)), "{platform}");

            let plan = plan_compute_with_state(
                &stack_with_volume("40Gi"),
                platform,
                None,
                Some(&installed),
            )
            .expect("a larger release default grows the volume");
            assert_eq!(api_volume(&plan), (Some(40), Some(30)), "{platform}");

            // A selection is the deployment's own choice, so it still cannot shrink.
            let shrinking: ComputeSettings = serde_json::from_value(serde_json::json!({
                "containers": {"api": {"volumeSizeGib": 25}}
            }))
            .unwrap();
            let error = plan_compute_with_state(
                &stack_with_volume("20Gi"),
                platform,
                Some(&shrinking),
                Some(&installed),
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("cannot shrink from 30 to 25"),
                "{error}"
            );
        }
    }

    /// Setup sources (CloudFormation parameters, Terraform variables, CLI config files) cannot see
    /// growth made through a compute update. Their lower values keep the installed size; equal
    /// or larger values, and containers without an installed volume, are left alone.
    #[test]
    fn setup_source_volume_sizes_below_installed_keep_the_installed_size() {
        let mut installed = installed_with_volume(Platform::Aws, "30Gi");
        let mut worker = stack_with_volume("10Gi").resources["api"].config.clone();
        worker
            .downcast_mut::<Container>()
            .unwrap()
            .persistent_storage = None;
        installed.resources.insert(
            "worker".into(),
            crate::StackResourceState::new_pending("Container".into(), worker, None, vec![]),
        );
        let mut settings: ComputeSettings = serde_json::from_value(serde_json::json!({
            "containers": {
                "api": {"volumeSizeGib": 25, "cpu": 2},
                "worker": {"volumeSizeGib": 5},
                "new": {"volumeSizeGib": 8}
            }
        }))
        .unwrap();

        let kept = crate::container_resources::keep_volume_sizes_over_setup_source(
            &mut settings,
            Some(&installed),
            None,
        );

        assert_eq!(
            kept,
            vec![crate::container_resources::KeptVolumeSize {
                container_id: "api".into(),
                requested_gib: 25,
                kept_gib: 30,
            }]
        );
        assert_eq!(settings.containers["api"].volume_size_gib, Some(30));
        assert_eq!(
            settings.containers["api"].cpu,
            Some(serde_json::Number::from(2))
        );
        assert_eq!(settings.containers["worker"].volume_size_gib, Some(5));
        assert_eq!(settings.containers["new"].volume_size_gib, Some(8));
        let plan = plan_compute_with_state(
            &stack_with_volume("20Gi"),
            Platform::Aws,
            Some(&ComputeSettings {
                containers: [("api".to_string(), settings.containers["api"].clone())].into(),
                ..Default::default()
            }),
            Some(&installed_with_volume(Platform::Aws, "30Gi")),
        )
        .expect("the kept size plans");
        assert_eq!(api_volume(&plan), (Some(30), Some(30)));

        let mut growing: ComputeSettings = serde_json::from_value(serde_json::json!({
            "containers": {"api": {"volumeSizeGib": 35}}
        }))
        .unwrap();
        assert!(
            crate::container_resources::keep_volume_sizes_over_setup_source(
                &mut growing,
                Some(&installed),
                None,
            )
            .is_empty()
        );
        assert_eq!(growing.containers["api"].volume_size_gib, Some(35));

        // A growth the deployment chose but has not applied yet is not undone either.
        let chosen: ComputeSettings = serde_json::from_value(serde_json::json!({
            "containers": {"api": {"volumeSizeGib": 40}}
        }))
        .unwrap();
        let mut stale: ComputeSettings = serde_json::from_value(serde_json::json!({
            "containers": {"api": {"volumeSizeGib": 25}}
        }))
        .unwrap();
        let kept = crate::container_resources::keep_volume_sizes_over_setup_source(
            &mut stale,
            Some(&installed),
            Some(&chosen),
        );
        assert_eq!(kept[0].kept_gib, 40);
        assert_eq!(stale.containers["api"].volume_size_gib, Some(40));

        // Before anything is installed (a first install whose preflights failed), a smaller
        // value is a correction of the saved choice and is kept as asked.
        let mut correction: ComputeSettings = serde_json::from_value(serde_json::json!({
            "containers": {"api": {"volumeSizeGib": 20}}
        }))
        .unwrap();
        for nothing_installed in [None, Some(&StackState::new(Platform::Aws))] {
            assert!(
                crate::container_resources::keep_volume_sizes_over_setup_source(
                    &mut correction,
                    nothing_installed,
                    Some(&chosen),
                )
                .is_empty()
            );
            assert_eq!(correction.containers["api"].volume_size_gib, Some(20));
        }
    }

    #[test]
    fn installed_storage_cannot_be_removed_or_remounted_on_any_provider() {
        for platform in [
            Platform::Aws,
            Platform::Gcp,
            Platform::Azure,
            Platform::Kubernetes,
        ] {
            let mut release = stack_with_container();
            release
                .resources
                .get_mut("api")
                .unwrap()
                .config
                .downcast_mut::<Container>()
                .unwrap()
                .persistent_storage = Some(crate::PersistentStorage {
                size: "20Gi".into(),
                mount_path: "/data".into(),
                backups: crate::VolumeBackups::default(),
                encryption_key: None,
            });
            let mut installed = StackState::new(platform);
            installed.resources.insert(
                "api".into(),
                crate::StackResourceState::new_pending(
                    "Container".into(),
                    release.resources["api"].config.clone(),
                    None,
                    vec![],
                ),
            );
            for remove in [false, true] {
                let mut desired = release.clone();
                let storage = &mut desired
                    .resources
                    .get_mut("api")
                    .unwrap()
                    .config
                    .downcast_mut::<Container>()
                    .unwrap()
                    .persistent_storage;
                if remove {
                    *storage = None;
                } else {
                    storage.as_mut().unwrap().mount_path = "/other".into();
                }
                let error = plan_compute_with_state(&desired, platform, None, Some(&installed))
                    .unwrap_err();
                assert_eq!(error.code, "CONTAINER_RESOURCE_SELECTION_INVALID");
                assert!(
                    error.to_string().contains(if remove {
                        "removing installed"
                    } else {
                        "mount path"
                    }),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn release_volume_defaults_obey_provider_bounds_without_a_selection() {
        for (platform, size) in [(Platform::Gcp, "5Gi"), (Platform::Azure, "40000Gi")] {
            let mut stack = stack_with_container();
            stack
                .resources
                .get_mut("api")
                .unwrap()
                .config
                .downcast_mut::<Container>()
                .unwrap()
                .persistent_storage = Some(crate::PersistentStorage {
                size: size.into(),
                mount_path: "/data".into(),
                backups: crate::VolumeBackups::default(),
                encryption_key: None,
            });
            let error = plan_compute(&stack, platform, None).unwrap_err();
            assert_eq!(error.code, "CONTAINER_RESOURCE_SELECTION_INVALID");
            assert!(error.to_string().contains("must be between"));
        }
    }

    #[test]
    fn volume_capacity_parsing_rejects_overflow_and_preserves_legacy_units() {
        use crate::container_resources::parse_volume_size_gib;
        for (value, size) in [
            ("20Gi", 20),
            ("20GiB", 20),
            ("20GB", 20),
            ("1Ti", 1024),
            ("1TB", 1000),
            ("1.5Ti", 1536),
            ("1536Mi", 2),
            ("0.5Gi", 1),
            ("1073741824", 1),
        ] {
            assert_eq!(parse_volume_size_gib(value).unwrap(), size);
        }
        for value in ["0Gi", "-1Gi", "NaNGi", "4294967295Ti", "65537Gi"] {
            assert!(parse_volume_size_gib(value).is_err(), "{value}");
        }
    }

    fn stack_with_container() -> Stack {
        let container = Container::new("api".to_string())
            .code(ContainerCode::Image {
                image: "api:latest".to_string(),
            })
            .cpu(ResourceSpec {
                min: "1".to_string(),
                desired: "2".to_string(),
            })
            .memory(ResourceSpec {
                min: "2Gi".to_string(),
                desired: "4Gi".to_string(),
            })
            .permissions("api".to_string())
            .build();
        Stack {
            id: "test".to_string(),
            resources: [(
                "api".to_string(),
                ResourceEntry {
                    config: Resource::new(container),
                    lifecycle: ResourceLifecycle::Live,
                    dependencies: Vec::new(),
                    display_name: None,
                    description: None,
                    remote_access: false,
                    enabled_when: None,
                },
            )]
            .into_iter()
            .collect(),
            permissions: crate::permissions::PermissionsConfig::default(),
            supported_platforms: None,
            inputs: vec![],
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
        }
    }

    #[test]
    fn serverless_workers_and_storage_do_not_allocate_machine_pools() {
        let mut stack = stack_with_container();
        stack.resources.clear();
        for (id, resource) in [
            (
                "api",
                Resource::new(
                    Worker::new("api".to_string())
                        .code(WorkerCode::Image {
                            image: "example/worker:v1".to_string(),
                        })
                        .permissions("execution".to_string())
                        .build(),
                ),
            ),
            (
                "data",
                Resource::new(Storage::new("data".to_string()).build()),
            ),
        ] {
            stack.resources.insert(
                id.to_string(),
                ResourceEntry {
                    config: resource,
                    lifecycle: ResourceLifecycle::Frozen,
                    dependencies: Vec::new(),
                    display_name: None,
                    description: None,
                    remote_access: false,
                    enabled_when: None,
                },
            );
        }

        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let plan = plan_compute(&stack, platform, None).expect("plan should build");
            assert!(plan.pools.is_empty(), "serverless plan allocated {plan:?}");
        }
    }

    #[test]
    fn empty_stack_does_not_allocate_machine_pools() {
        let mut stack = stack_with_container();
        stack.resources.clear();
        let plan = plan_compute(&stack, Platform::Aws, None).expect("plan should build");
        assert!(plan.pools.is_empty());
    }

    #[test]
    fn explicit_cluster_without_workloads_only_plans_declared_pools() {
        let mut stack = stack_with_container();
        stack.resources.clear();
        let cluster = ComputeCluster::new("compute".to_string())
            .capacity_group(CapacityGroup {
                group_id: "batch".to_string(),
                instance_type: Some("t4g.medium".to_string()),
                profile: None,
                min_size: 1,
                max_size: 1,
                scale_policy: None,
                nested_virtualization: None,
                data_disk_gib_range: None,
            })
            .build();
        stack.resources.insert(
            "compute".to_string(),
            ResourceEntry {
                config: Resource::new(cluster),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let plan = plan_compute(&stack, Platform::Aws, None).expect("plan should build");
        assert_eq!(plan.pools.len(), 1);
        assert_eq!(plan.pools[0].pool_id, "batch");
        assert!(plan.pools[0].errors.is_empty());
    }

    #[test]
    fn cloud_plan_recommends_provider_machine_without_mutating_selection() {
        let stack = stack_with_container();

        let plan = plan_compute(&stack, Platform::Aws, None).expect("plan should build");

        let pool = plan.pools.first().expect("general pool should exist");
        assert_eq!(pool.pool_id, "general");
        assert_eq!(pool.workloads, vec!["api"]);
        assert!(pool.selected.machine().is_some());
        assert!(pool.machines.iter().any(|machine| machine.recommended));
    }

    #[test]
    fn cloud_plan_only_offers_machines_matching_the_default_image_target() {
        let stack = stack_with_container();

        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let plan = plan_compute(&stack, platform, None).expect("plan should build");
            let pool = plan.pools.first().expect("general pool should exist");
            let expected = instance_catalog::default_architecture(platform)
                .expect("managed cloud should have a default architecture");

            assert!(pool.machines.iter().any(|machine| machine.available));
            for machine in &pool.machines {
                let spec = instance_catalog::find_instance_type(platform, &machine.machine)
                    .expect("every option is a catalog machine");
                if machine.available {
                    assert_eq!(spec.architecture, expected, "{}", machine.machine);
                }
                assert_eq!(
                    machine
                        .unavailable_reasons
                        .contains(&MachineUnavailableReason::Architecture),
                    spec.architecture != expected,
                    "{}",
                    machine.machine
                );
            }
        }
    }

    #[test]
    fn selected_machine_is_preserved_as_static_deployment_choice() {
        let stack = stack_with_container();
        let settings = ComputeSettings {
            containers: Default::default(),
            pools: [(
                "general".to_string(),
                ComputePoolSelection::Fixed {
                    machines: 1,
                    machine: Some("m7g.xlarge".to_string()),
                    failure_domains: None,
                    data_disk_gib: None,
                },
            )]
            .into_iter()
            .collect(),
        };

        let plan = plan_compute(&stack, Platform::Aws, Some(&settings)).expect("plan should build");

        let pool = plan.pools.first().expect("general pool should exist");
        assert_eq!(pool.selected.machine(), Some("m7g.xlarge"));
        assert!(pool.errors.is_empty());
    }

    #[test]
    fn configurable_cloud_disk_satisfies_storage_above_fixed_local_catalog() {
        let mut stack = stack_with_container();
        let container = stack
            .resources
            .get_mut("api")
            .and_then(|entry| entry.config.downcast_mut::<Container>())
            .expect("test stack should contain a container");
        container.ephemeral_storage = Some("8000Gi".to_string());
        let settings = ComputeSettings {
            containers: Default::default(),
            pools: [(
                "storage".to_string(),
                ComputePoolSelection::Fixed {
                    machines: 1,
                    machine: Some("m8i.2xlarge".to_string()),
                    failure_domains: None,
                    data_disk_gib: None,
                },
            )]
            .into_iter()
            .collect(),
        };

        let plan = plan_compute(&stack, Platform::Aws, Some(&settings)).expect("plan should build");
        let pool = plan.pools.first().expect("general pool should exist");
        assert!(pool.errors.is_empty());
        let selected = pool
            .machines
            .iter()
            .find(|option| option.machine == "m8i.2xlarge")
            .expect("selected machine should remain an option");
        assert_eq!(
            selected.profile.ephemeral_storage_bytes,
            8_000 * 1024 * 1024 * 1024
        );
    }

    #[test]
    fn selected_machine_defines_architecture_when_workloads_do_not() {
        let stack = stack_with_container();
        let settings = ComputeSettings {
            containers: Default::default(),
            pools: [(
                "general".to_string(),
                ComputePoolSelection::Fixed {
                    machines: 1,
                    machine: Some("m7i.xlarge".to_string()),
                    failure_domains: None,
                    data_disk_gib: None,
                },
            )]
            .into_iter()
            .collect(),
        };

        let plan = plan_compute(&stack, Platform::Aws, Some(&settings)).expect("plan should build");

        let pool = plan.pools.first().expect("general pool should exist");
        assert!(pool.errors.is_empty());
        assert!(pool.machines.iter().any(|machine| machine.available));
        assert!(pool
            .machines
            .iter()
            .filter(|machine| machine.available)
            .all(|machine| machine.profile.architecture == Some(Architecture::X86_64)));
    }

    #[test]
    fn graviton4_compute_machine_can_be_selected() {
        let stack = stack_with_container();
        let settings = ComputeSettings {
            containers: Default::default(),
            pools: [(
                "general".to_string(),
                ComputePoolSelection::Fixed {
                    machines: 1,
                    machine: Some("c8g.2xlarge".to_string()),
                    failure_domains: None,
                    data_disk_gib: None,
                },
            )]
            .into_iter()
            .collect(),
        };

        let plan = plan_compute(&stack, Platform::Aws, Some(&settings)).expect("plan should build");

        let pool = plan.pools.first().expect("general pool should exist");
        assert!(pool.errors.is_empty(), "{:?}", pool.errors);
        let selected = pool
            .machines
            .iter()
            .find(|option| option.machine == "c8g.2xlarge")
            .expect("selected machine should be offered");
        assert!(selected.recommended);
        assert_eq!(selected.profile.architecture, Some(Architecture::Arm64));
    }

    #[test]
    fn explicit_capacity_group_requirements_are_merged_with_workloads() {
        let mut stack = stack_with_container();
        let cluster = ComputeCluster::new("compute".to_string())
            .capacity_group(CapacityGroup {
                group_id: "general".to_string(),
                instance_type: None,
                profile: Some(MachineProfile {
                    cpu: "4".to_string(),
                    memory_bytes: 16 * 1024 * 1024 * 1024,
                    ephemeral_storage_bytes: 20 * 1024 * 1024 * 1024,
                    architecture: Some(Architecture::X86_64),
                    gpu: None,
                    data_disk: None,
                }),
                min_size: 2,
                max_size: 5,
                scale_policy: None,
                nested_virtualization: Some(true),
                data_disk_gib_range: None,
            })
            .build();
        stack.resources.insert(
            "compute".to_string(),
            ResourceEntry {
                config: Resource::new(cluster),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let plan = plan_compute(&stack, Platform::Aws, None).expect("plan should build");

        let pool = plan.pools.first().expect("general pool should exist");
        let machine = pool
            .selected
            .machine()
            .expect("AWS selection should include a machine");
        let spec = instance_catalog::find_instance_type(Platform::Aws, machine)
            .expect("selected machine should exist in the catalog");
        assert!(spec.is_nested_virt_capable());
        assert_eq!(pool.selected.min_size(), 2);
        assert_eq!(pool.selected.max_size(), 5);
        assert!(pool.errors.is_empty());
    }

    /// The pool path deployment packages plan: a nested-virtualization pool that
    /// leaves the architecture unset must resolve to the x86_64 machines AWS
    /// offers for it, the same machine the image build resolves.
    /// A machine the plan marks available is one a pin of it accepts: one replica of the
    /// pool's workloads fits after the host reserve.
    #[test]
    fn available_machines_fit_one_replica_after_the_host_reserve() {
        let mut stack = stack_with_container();
        stack
            .resources
            .get_mut("api")
            .unwrap()
            .config
            .downcast_mut::<Container>()
            .unwrap()
            .cpu = ResourceSpec {
            min: "4".into(),
            desired: "4".into(),
        };
        let plan = plan_compute(&stack, Platform::Aws, None).expect("plan should build");
        let available: Vec<_> = plan.pools[0]
            .machines
            .iter()
            .filter(|option| option.available)
            .map(|option| option.machine.clone())
            .collect();
        assert!(!available.is_empty());
        assert!(!available.contains(&"t3.xlarge".to_string()));
        for machine in available {
            let settings: ComputeSettings = serde_json::from_value(serde_json::json!({
                "pools":{"general":{"mode":"fixed","machines":1,"machine":machine}}
            }))
            .unwrap();
            let pinned = plan_compute(&stack, Platform::Aws, Some(&settings)).unwrap();
            assert!(
                pinned.pools[0].errors.is_empty(),
                "{machine} is listed as available: {:?}",
                pinned.pools[0].errors
            );
        }
    }

    /// A pool without workloads carries only its machine's profile, so that machine stays
    /// available: the host reserve applies to workload demand, not to the machine itself.
    #[test]
    fn a_pool_without_workloads_keeps_its_own_machine_available() {
        let spec = instance_catalog::find_instance_type(Platform::Aws, "m7g.large").unwrap();
        let mut stack = stack_with_container();
        stack.resources.remove("api");
        stack.resources.insert(
            "compute".to_string(),
            ResourceEntry {
                config: Resource::new(
                    ComputeCluster::new("compute".to_string())
                        .capacity_group(CapacityGroup {
                            group_id: "general".to_string(),
                            instance_type: Some("m7g.large".to_string()),
                            profile: Some(spec.to_machine_profile()),
                            min_size: 1,
                            max_size: 1,
                            scale_policy: None,
                            nested_virtualization: None,
                            data_disk_gib_range: None,
                        })
                        .build(),
                ),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        let plan = plan_compute(&stack, Platform::Aws, None).expect("plan should build");
        let option = plan.pools[0]
            .machines
            .iter()
            .find(|option| option.machine == "m7g.large")
            .expect("m7g.large should be listed");
        assert!(option.available, "{:?}", option.unavailable_reasons);
    }

    #[test]
    fn nested_pool_runs_on_a_chosen_bare_metal_machine() {
        let mut stack = stack_with_container();
        let cluster = ComputeCluster::new("compute".to_string())
            .capacity_group(CapacityGroup {
                group_id: "general".to_string(),
                instance_type: Some("c8id.metal-48xl".to_string()),
                profile: Some(MachineProfile {
                    cpu: "4".to_string(),
                    memory_bytes: 16 * 1024 * 1024 * 1024,
                    ephemeral_storage_bytes: 20 * 1024 * 1024 * 1024,
                    architecture: None,
                    gpu: None,
                    data_disk: None,
                }),
                min_size: 1,
                max_size: 1,
                scale_policy: None,
                nested_virtualization: Some(true),
                data_disk_gib_range: None,
            })
            .build();
        stack.resources.insert(
            "compute".to_string(),
            ResourceEntry {
                config: Resource::new(cluster),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let plan = plan_compute(&stack, Platform::Aws, None).expect("plan should build");

        let pool = plan.pools.first().expect("general pool should exist");
        assert!(pool.errors.is_empty(), "{:?}", pool.errors);
        assert_eq!(pool.selected.machine(), Some("c8id.metal-48xl"));
        let option = pool
            .machines
            .iter()
            .find(|option| option.machine == "c8id.metal-48xl")
            .expect("bare metal is listed");
        assert!(option.available, "{:?}", option.unavailable_reasons);
        assert!(option.nested_virtualization);
        let recommended = pool
            .recommended
            .machine()
            .expect("a machine is recommended");
        assert!(
            !instance_catalog::find_instance_type(Platform::Aws, recommended)
                .expect("recommended machine is in the catalog")
                .bare_metal,
            "{recommended} is bare metal"
        );
    }

    #[test]
    fn nested_pool_without_architecture_plans_an_aws_machine() {
        let mut stack = stack_with_container();
        let cluster = ComputeCluster::new("compute".to_string())
            .capacity_group(CapacityGroup {
                group_id: "general".to_string(),
                instance_type: None,
                profile: Some(MachineProfile {
                    cpu: "4".to_string(),
                    memory_bytes: 16 * 1024 * 1024 * 1024,
                    ephemeral_storage_bytes: 20 * 1024 * 1024 * 1024,
                    architecture: None,
                    gpu: None,
                    data_disk: None,
                }),
                min_size: 1,
                max_size: 1,
                scale_policy: None,
                nested_virtualization: Some(true),
                data_disk_gib_range: None,
            })
            .build();
        stack.resources.insert(
            "compute".to_string(),
            ResourceEntry {
                config: Resource::new(cluster),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let plan = plan_compute(&stack, Platform::Aws, None).expect("plan should build");

        let pool = plan.pools.first().expect("general pool should exist");
        assert!(pool.errors.is_empty(), "{:?}", pool.errors);
        let machine = pool
            .selected
            .machine()
            .expect("AWS selection should include a machine");
        let spec = instance_catalog::find_instance_type(Platform::Aws, machine)
            .expect("selected machine should exist in the catalog");
        assert!(
            spec.is_nested_virt_capable(),
            "{machine} is not nested-capable"
        );
        assert_eq!(spec.architecture, Architecture::X86_64);

        // Every AWS machine is listed, in catalog order: category, series, then vCPU.
        let catalog = instance_catalog::catalog_for_platform(Platform::Aws);
        assert_eq!(
            pool.machines
                .iter()
                .map(|option| option.machine.as_str())
                .collect::<Vec<_>>(),
            catalog.iter().map(|spec| spec.name).collect::<Vec<_>>()
        );
        // The pool needs 4 vCPU and 16 GiB per replica, on a nested-capable x86 machine.
        for (option, spec) in pool.machines.iter().zip(&catalog) {
            let fits = spec.is_nested_virt_capable()
                && spec.architecture == Architecture::X86_64
                && spec.vcpu >= 4
                && spec.memory_bytes >= 16 * GIB
                && (spec.has_configurable_ephemeral_storage()
                    || spec.ephemeral_storage_bytes >= 20 * GIB);
            assert_eq!(option.available, fits, "{}", option.machine);
            assert_eq!(
                option.available,
                option.unavailable_reasons.is_empty(),
                "{}",
                option.machine
            );
        }

        let option = |name: &str| {
            pool.machines
                .iter()
                .find(|option| option.machine == name)
                .unwrap_or_else(|| panic!("{name} should be listed"))
        };
        let reasons = |name: &str| option(name).unavailable_reasons.clone();
        assert_eq!(reasons("m8i.xlarge"), vec![]);
        assert_eq!(
            reasons("m8i.large"),
            vec![
                MachineUnavailableReason::Cpu,
                MachineUnavailableReason::Memory
            ]
        );
        assert_eq!(
            reasons("c8i.xlarge"),
            vec![MachineUnavailableReason::Memory]
        );
        assert_eq!(
            reasons("m7g.xlarge"),
            vec![
                MachineUnavailableReason::Architecture,
                MachineUnavailableReason::NestedVirtualization
            ]
        );
        assert_eq!(
            reasons("t3.xlarge"),
            vec![MachineUnavailableReason::NestedVirtualization]
        );
        assert_eq!(
            reasons("t4g.micro"),
            vec![
                MachineUnavailableReason::Architecture,
                MachineUnavailableReason::NestedVirtualization,
                MachineUnavailableReason::Cpu,
                MachineUnavailableReason::Memory
            ]
        );

        let large = option("m8i.24xlarge");
        assert!(large.available);
        assert_eq!(large.series, "m8i");
        assert_eq!(large.category, InstanceFamily::GeneralPurpose);
        assert_eq!(large.label, "General purpose · Intel · 8th gen");
        assert!(large.nested_virtualization);
        assert_eq!(large.local_storage, None);
        let local = option("i7i.xlarge");
        assert!(local.available);
        assert_eq!(local.category, InstanceFamily::StorageOptimized);
        // AWS reports 937 decimal GB of local NVMe.
        assert_eq!(local.local_storage, Some(893_592 * 1024 * 1024));

        let wire = serde_json::to_value(large).expect("option should serialize");
        assert_eq!(wire["category"], "generalPurpose");
        assert_eq!(wire["nestedVirtualization"], true);
        assert_eq!(wire["unavailableReasons"], serde_json::json!([]));
        assert!(wire.get("localStorage").is_none());
        let wire = serde_json::to_value(option("m7g.xlarge")).expect("option should serialize");
        assert_eq!(wire["available"], false);
        assert_eq!(
            wire["unavailableReasons"],
            serde_json::json!(["architecture", "nestedVirtualization"])
        );
        assert_eq!(
            serde_json::to_value(local).expect("option should serialize")["localStorage"],
            893_592u64 * 1024 * 1024
        );
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    /// A stack with one declared `general` pool. `data_disk_gib` is the
    /// declared size (the default for a range) and `range` the sizes offered.
    fn stack_with_data_disk_pool(
        data_disk_gib: Option<u64>,
        range: Option<ComputeChoiceRange>,
    ) -> Stack {
        let mut stack = stack_with_container();
        let cluster = ComputeCluster::new("compute".to_string())
            .capacity_group(CapacityGroup {
                group_id: "general".to_string(),
                instance_type: None,
                profile: Some(MachineProfile {
                    cpu: "2".to_string(),
                    memory_bytes: 8 * GIB,
                    ephemeral_storage_bytes: 20 * GIB,
                    architecture: None,
                    gpu: None,
                    data_disk: data_disk_gib.map(|gib| crate::DataDiskRequirement {
                        size_bytes: gib * GIB,
                    }),
                }),
                min_size: 1,
                max_size: 1,
                scale_policy: None,
                nested_virtualization: None,
                data_disk_gib_range: range,
            })
            .build();
        stack.resources.insert(
            "compute".to_string(),
            ResourceEntry {
                config: Resource::new(cluster),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        stack
    }

    fn data_disk_selection(data_disk_gib: Option<u32>) -> ComputeSettings {
        ComputeSettings {
            pools: [(
                "general".to_string(),
                ComputePoolSelection::Fixed {
                    machines: 1,
                    machine: None,
                    failure_domains: None,
                    data_disk_gib,
                },
            )]
            .into_iter()
            .collect(),
            containers: HashMap::new(),
        }
    }

    fn general_pool(plan: &ComputePlan) -> &ComputePoolPlan {
        plan.pools
            .iter()
            .find(|pool| pool.pool_id == "general")
            .expect("general pool should be planned")
    }

    #[test]
    fn a_deployment_chooses_its_data_disk_within_the_declared_range() {
        let range = ComputeChoiceRange {
            min: 0,
            max: 4096,
            default: 200,
        };
        let stack = stack_with_data_disk_pool(Some(200), Some(range));
        for platform in [Platform::Aws, Platform::Machines] {
            for (selected, expected_gib) in [(None, 200), (Some(50), 50), (Some(0), 0)] {
                let settings = data_disk_selection(selected);
                let plan = plan_compute(&stack, platform, Some(&settings)).expect("plan");
                let pool = general_pool(&plan);
                assert!(
                    pool.errors.is_empty(),
                    "{platform} {selected:?}: {:?}",
                    pool.errors
                );
                assert_eq!(
                    pool.data_disk,
                    Some(ComputePoolDataDiskPlan {
                        min_gib: 0,
                        max_gib: 4096,
                        default_gib: 200,
                        selected_gib: expected_gib,
                    }),
                    "{platform} {selected:?}"
                );
                // An omitted choice stays omitted, so later releases can move the default.
                assert_eq!(pool.selected.data_disk_gib(), selected, "{platform}");
            }

            let settings = data_disk_selection(Some(5000));
            let plan = plan_compute(&stack, platform, Some(&settings)).expect("plan");
            assert_eq!(
                general_pool(&plan).errors,
                vec!["pool 'general' data disk must be between 0 and 4096 GiB; dataDiskGib 5000 is outside that range".to_string()],
                "{platform}"
            );
        }
    }

    #[test]
    fn a_fixed_or_absent_data_disk_refuses_another_size() {
        let fixed = stack_with_data_disk_pool(Some(100), None);
        let plan = plan_compute(&fixed, Platform::Aws, None).expect("plan");
        assert_eq!(
            general_pool(&plan).data_disk,
            Some(ComputePoolDataDiskPlan {
                min_gib: 100,
                max_gib: 100,
                default_gib: 100,
                selected_gib: 100,
            })
        );
        let plan = plan_compute(&fixed, Platform::Aws, Some(&data_disk_selection(Some(200))))
            .expect("plan");
        assert_eq!(
            general_pool(&plan).errors,
            vec![
                "pool 'general' has a fixed 100 GiB data disk; dataDiskGib 200 cannot be chosen"
                    .to_string()
            ]
        );

        let absent = stack_with_data_disk_pool(None, None);
        let plan = plan_compute(&absent, Platform::Aws, Some(&data_disk_selection(Some(0))))
            .expect("plan");
        assert!(general_pool(&plan).errors.is_empty());
        assert_eq!(general_pool(&plan).data_disk, None);
        let plan = plan_compute(&absent, Platform::Aws, Some(&data_disk_selection(Some(50))))
            .expect("plan");
        assert_eq!(
            general_pool(&plan).errors,
            vec![
                "pool 'general' declares no data disk, so dataDiskGib 50 cannot be chosen"
                    .to_string()
            ]
        );
    }

    #[test]
    fn materialized_machine_profile_is_not_counted_as_workload_demand() {
        let mut stack = stack_with_container();
        let selected = instance_catalog::find_instance_type(Platform::Aws, "m7g.xlarge")
            .expect("machine should exist in catalog");
        let cluster = ComputeCluster::new("compute".to_string())
            .capacity_group(CapacityGroup {
                group_id: "general".to_string(),
                instance_type: Some(selected.name.to_string()),
                profile: Some(selected.to_machine_profile()),
                min_size: 1,
                max_size: 1,
                scale_policy: None,
                nested_virtualization: None,
                data_disk_gib_range: None,
            })
            .build();
        stack.resources.insert(
            "compute".to_string(),
            ResourceEntry {
                config: Resource::new(cluster),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let plan = plan_compute(&stack, Platform::Aws, None).expect("plan should build");
        let pool = plan.pools.first().expect("general pool should exist");

        assert_eq!(pool.requirements.cpu, "2");
        assert_eq!(pool.requirements.memory_bytes, 4 * 1024 * 1024 * 1024);
        assert_eq!(pool.recommended.machine(), Some("m7g.xlarge"));
        assert!(pool
            .machines
            .iter()
            .any(|option| option.machine == "m7g.xlarge"));
    }

    #[test]
    fn nested_x86_fixed_range_pool_preserves_bounds_and_rejects_graviton() {
        let daemon = Daemon::new("vm-runtime-loader".to_string())
            .code(DaemonCode::Image {
                image: "example.com/vm-runtime:latest".to_string(),
            })
            .cluster("vm-runtime".to_string())
            .cpu(ResourceSpec {
                min: "2".to_string(),
                desired: "2".to_string(),
            })
            .memory(ResourceSpec {
                min: "4Gi".to_string(),
                desired: "4Gi".to_string(),
            })
            .permissions("loader".to_string())
            .build();
        let cluster = ComputeCluster::new("vm-runtime".to_string())
            .capacity_group(CapacityGroup {
                group_id: "general".to_string(),
                instance_type: None,
                profile: Some(MachineProfile {
                    cpu: "4".to_string(),
                    memory_bytes: 16 * 1024 * 1024 * 1024,
                    ephemeral_storage_bytes: 20 * 1024 * 1024 * 1024,
                    architecture: Some(Architecture::X86_64),
                    gpu: None,
                    data_disk: None,
                }),
                min_size: 2,
                max_size: 2,
                scale_policy: Some(CapacityGroupScalePolicy::Fixed {
                    machines: ComputeChoiceRange {
                        min: 1,
                        max: 5,
                        default: 2,
                    },
                }),
                nested_virtualization: Some(true),
                data_disk_gib_range: None,
            })
            .build();
        let stack = Stack {
            id: "vm-runtime".to_string(),
            resources: [
                (
                    "vm-runtime-loader".to_string(),
                    ResourceEntry {
                        config: Resource::new(daemon),
                        lifecycle: ResourceLifecycle::Live,
                        dependencies: Vec::new(),
                        display_name: None,
                        description: None,
                        remote_access: false,
                        enabled_when: None,
                    },
                ),
                (
                    "vm-runtime".to_string(),
                    ResourceEntry {
                        config: Resource::new(cluster),
                        lifecycle: ResourceLifecycle::Frozen,
                        dependencies: Vec::new(),
                        display_name: None,
                        description: None,
                        remote_access: false,
                        enabled_when: None,
                    },
                ),
            ]
            .into_iter()
            .collect(),
            permissions: crate::permissions::PermissionsConfig::default(),
            supported_platforms: None,
            inputs: vec![],
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
        };

        let plan = plan_compute(&stack, Platform::Aws, None).expect("plan should build");
        let pool = plan.pools.first().expect("general pool should exist");
        assert_eq!(pool.recommended.machine(), Some("m8i.2xlarge"));
        assert_eq!(pool.recommended.min_size(), 2);
        assert_eq!(pool.recommended.max_size(), 2);
        assert_eq!(
            pool.scale,
            CapacityGroupScalePolicy::Fixed {
                machines: ComputeChoiceRange {
                    min: 1,
                    max: 5,
                    default: 2,
                },
            }
        );
        let graviton = pool
            .machines
            .iter()
            .find(|option| option.machine == "m7g.2xlarge")
            .expect("every AWS machine is listed");
        assert!(!graviton.available);
        assert_eq!(
            graviton.unavailable_reasons,
            vec![
                MachineUnavailableReason::Architecture,
                MachineUnavailableReason::NestedVirtualization
            ]
        );

        let invalid_settings = ComputeSettings {
            containers: Default::default(),
            pools: [(
                "general".to_string(),
                ComputePoolSelection::Fixed {
                    machines: 2,
                    machine: Some("m7g.2xlarge".to_string()),
                    failure_domains: None,
                    data_disk_gib: None,
                },
            )]
            .into_iter()
            .collect(),
        };
        let invalid_plan = plan_compute(&stack, Platform::Aws, Some(&invalid_settings))
            .expect("plan should build");
        assert_eq!(
            invalid_plan.pools[0].errors,
            vec!["aws machine 'm7g.2xlarge' does not satisfy pool 'general' requirements"]
        );
    }

    fn declared_pool_errors(
        scale: CapacityGroupScalePolicy,
        selection: ComputePoolSelection,
    ) -> Vec<String> {
        let mut stack = stack_with_container();
        let cluster = ComputeCluster::new("compute".to_string())
            .capacity_group(CapacityGroup {
                group_id: "general".to_string(),
                instance_type: None,
                profile: None,
                min_size: scale.default_min_size(),
                max_size: scale.default_max_size(),
                scale_policy: Some(scale),
                nested_virtualization: None,
                data_disk_gib_range: None,
            })
            .build();
        stack.resources.insert(
            "compute".to_string(),
            ResourceEntry {
                config: Resource::new(cluster),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        let settings = ComputeSettings {
            containers: Default::default(),
            pools: [("general".to_string(), selection)].into_iter().collect(),
        };
        plan_compute(&stack, Platform::Aws, Some(&settings))
            .expect("plan should build")
            .pools
            .remove(0)
            .errors
    }

    fn range(min: u32, max: u32, default: u32) -> ComputeChoiceRange {
        ComputeChoiceRange { min, max, default }
    }

    #[test]
    fn generated_pool_offers_the_recommendation_as_a_default_not_a_bound() {
        let mut stack = stack_with_container();
        let api = stack
            .resources
            .get_mut("api")
            .and_then(|entry| entry.config.downcast_mut::<Container>())
            .expect("test stack should contain a container");
        api.autoscaling = Some(crate::ContainerAutoscaling {
            min: 1,
            desired: 1,
            max: 3,
            target_cpu_percent: Some(70.0),
            target_memory_percent: None,
            target_http_in_flight_per_replica: None,
            max_http_p95_latency_ms: None,
        });

        // Three replicas at most, one machine each, plus one for a rolling update.
        let plan = plan_compute(&stack, Platform::Aws, None).expect("plan should build");
        let pool = &plan.pools[0];
        assert_eq!(
            pool.scale,
            CapacityGroupScalePolicy::Autoscale {
                min: range(1, 100, 1),
                max: range(1, 100, 4),
            }
        );
        assert_eq!(
            (pool.recommended.min_size(), pool.recommended.max_size()),
            (1, 4)
        );
        assert!(pool.errors.is_empty());
    }

    /// A one-replica container fills its one machine, so a release has nowhere to start the
    /// new replica before stopping the old one. The default pool autoscales 1-2 so it can, on
    /// the same machine type: the extra machine is only there during a release.
    #[test]
    fn generated_pool_has_room_to_start_a_new_replica_before_stopping_the_old_one() {
        let plan =
            plan_compute(&stack_with_container(), Platform::Aws, None).expect("plan should build");
        let pool = &plan.pools[0];
        assert_eq!(
            pool.scale,
            CapacityGroupScalePolicy::Autoscale {
                min: range(1, 100, 1),
                max: range(1, 100, 2),
            }
        );
        assert_eq!(
            (pool.recommended.min_size(), pool.recommended.max_size()),
            (1, 2)
        );
        assert!(matches!(
            pool.recommended,
            ComputePoolSelection::Autoscale { .. }
        ));
        assert!(pool.errors.is_empty());

        // A stateful container replaces in place, so its pool gets no extra machine.
        let mut stateful = stack_with_container();
        stateful
            .resources
            .get_mut("api")
            .and_then(|entry| entry.config.downcast_mut::<Container>())
            .expect("test stack should contain a container")
            .stateful = true;
        let stateful_plan =
            plan_compute(&stateful, Platform::Aws, None).expect("plan should build");
        let stateful_pool = &stateful_plan.pools[0];
        assert!(matches!(
            stateful_pool.recommended,
            ComputePoolSelection::Fixed { machines: 1, .. }
        ));

        // The extra machine doesn't change the machine type: both pools fit one replica per
        // machine on the same type.
        assert!(pool.recommended.machine().is_some());
        assert_eq!(
            pool.recommended.machine(),
            stateful_pool.recommended.machine()
        );

        // A saved choice is the installer's cost bound and stays as chosen.
        let saved = ComputeSettings {
            containers: Default::default(),
            pools: [(
                "general".to_string(),
                ComputePoolSelection::Fixed {
                    machines: 1,
                    machine: pool.recommended.machine().map(str::to_string),
                    failure_domains: None,
                    data_disk_gib: None,
                },
            )]
            .into_iter()
            .collect(),
        };
        let saved_plan = plan_compute(&stack_with_container(), Platform::Aws, Some(&saved))
            .expect("plan should build");
        assert_eq!(
            (
                saved_plan.pools[0].selected.min_size(),
                saved_plan.pools[0].selected.max_size()
            ),
            (1, 1)
        );
    }

    /// A pool larger than the offered machine count is sized onto bigger machines, so the
    /// offered fleet still holds it. The rolling-update machine doesn't change that.
    #[test]
    fn generated_pool_beyond_the_offered_fleet_is_sized_to_fit_it() {
        let mut stack = stack_with_container();
        stack
            .resources
            .get_mut("api")
            .and_then(|entry| entry.config.downcast_mut::<Container>())
            .expect("test stack should contain a container")
            .replicas = Some(400);

        let plan = plan_compute(&stack, Platform::Aws, None).expect("plan should build");
        let pool = &plan.pools[0];
        assert!(pool.errors.is_empty(), "{:?}", pool.errors);
        assert_eq!(pool.recommended.max_size(), GENERATED_POOL_MAX_MACHINES);
    }

    #[test]
    fn generated_pool_rejects_a_fleet_too_small_for_desired_replicas() {
        let mut stack = stack_with_container();
        let api = stack
            .resources
            .get_mut("api")
            .and_then(|entry| entry.config.downcast_mut::<Container>())
            .expect("test stack should contain a container");
        // 3 x 2 vCPU / 4 GiB requested at the desired count.
        api.replicas = Some(3);
        let selection = |machines| ComputeSettings {
            containers: Default::default(),
            pools: [(
                "general".to_string(),
                ComputePoolSelection::Fixed {
                    machines,
                    machine: Some("m7g.xlarge".to_string()),
                    failure_domains: None,
                    data_disk_gib: None,
                },
            )]
            .into_iter()
            .collect(),
        };

        // m7g.xlarge: 3.5 vCPU available after the host reserve.
        let errors = plan_compute(&stack, Platform::Aws, Some(&selection(1)))
            .expect("plan should build")
            .pools
            .remove(0)
            .errors;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].starts_with(
                "Pool 'general' is too small for its workloads: 1 x m7g.xlarge has 3.50 vCPU"
            ),
            "{errors:?}"
        );
        assert!(errors[0].contains("request 6.00 vCPU"), "{errors:?}");

        let errors = plan_compute(&stack, Platform::Aws, Some(&selection(2)))
            .expect("plan should build")
            .pools
            .remove(0)
            .errors;
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn fixed_and_equal_autoscale_bounds_are_interchangeable_for_declared_pools() {
        let fixed = |machines| ComputePoolSelection::Fixed {
            machines,
            machine: Some("m7g.xlarge".to_string()),
            failure_domains: None,
            data_disk_gib: None,
        };
        let autoscale = |min, max| ComputePoolSelection::Autoscale {
            min,
            max,
            machine: Some("m7g.xlarge".to_string()),
            failure_domains: None,
            data_disk_gib: None,
        };
        let declared_fixed = CapacityGroupScalePolicy::Fixed {
            machines: range(2, 4, 2),
        };
        let declared_autoscale = CapacityGroupScalePolicy::Autoscale {
            min: range(1, 3, 1),
            max: range(2, 6, 4),
        };

        assert!(declared_pool_errors(declared_fixed.clone(), autoscale(3, 3)).is_empty());
        assert_eq!(
            declared_pool_errors(declared_fixed.clone(), autoscale(2, 4)),
            vec!["Pool 'general' must use fixed mode with 2-4 machines; autoscale 2-4 is not allowed"]
        );
        assert_eq!(
            declared_pool_errors(declared_fixed, autoscale(5, 5)),
            vec!["Pool 'general' machine count 5 is outside the allowed range 2-4"]
        );

        // Fixed N must fit both the declared minimum and maximum ranges.
        assert!(declared_pool_errors(declared_autoscale.clone(), fixed(3)).is_empty());
        assert_eq!(
            declared_pool_errors(declared_autoscale.clone(), fixed(1)),
            vec!["Pool 'general' fixed machine count 1 is outside the allowed range 2-3"]
        );
        assert_eq!(
            declared_pool_errors(
                CapacityGroupScalePolicy::Autoscale {
                    min: range(1, 1, 1),
                    max: range(3, 5, 3),
                },
                fixed(1),
            ),
            vec!["Pool 'general' must use autoscale mode (minimum 1-1, maximum 3-5)"]
        );
        assert_eq!(
            declared_pool_errors(declared_autoscale, autoscale(1, 7)),
            vec!["Pool 'general' autoscale maximum 7 is outside the allowed range 2-6"]
        );
    }

    #[test]
    fn local_plan_has_no_provider_machine_choices() {
        let stack = stack_with_container();

        let plan = plan_compute(&stack, Platform::Local, None).expect("plan should build");

        let pool = plan.pools.first().expect("general pool should exist");
        assert_eq!(pool.selected.machine(), None);
        assert!(pool.machines.is_empty());
        assert!(pool.errors.is_empty());
    }

    /// One workload of a daemon-fit stack: a container (`replicas`) or a daemon (`None`).
    struct FitWorkload {
        id: &'static str,
        cpu: &'static str,
        memory: &'static str,
        replicas: Option<u32>,
        gated: bool,
    }

    fn container(
        id: &'static str,
        cpu: &'static str,
        memory: &'static str,
        replicas: u32,
    ) -> FitWorkload {
        FitWorkload {
            id,
            cpu,
            memory,
            replicas: Some(replicas),
            gated: false,
        }
    }

    fn daemon(id: &'static str, cpu: &'static str, memory: &'static str) -> FitWorkload {
        FitWorkload {
            id,
            cpu,
            memory,
            replicas: None,
            gated: false,
        }
    }

    fn gated(workload: FitWorkload) -> FitWorkload {
        FitWorkload {
            gated: true,
            ..workload
        }
    }

    fn daemon_fit_stack(workloads: Vec<FitWorkload>) -> Stack {
        let mut stack = stack_with_container();
        stack.resources.clear();
        for workload in workloads {
            let spec = |value: &str| ResourceSpec {
                min: value.to_string(),
                desired: value.to_string(),
            };
            let config = match workload.replicas {
                Some(replicas) => {
                    let mut container = Container::new(workload.id.to_string())
                        .code(ContainerCode::Image {
                            image: "example.com/app:latest".to_string(),
                        })
                        .cpu(spec(workload.cpu))
                        .memory(spec(workload.memory))
                        .permissions("app".to_string())
                        .build();
                    container.replicas = Some(replicas);
                    Resource::new(container)
                }
                None => Resource::new(
                    Daemon::new(workload.id.to_string())
                        .code(DaemonCode::Image {
                            image: "example.com/agent:latest".to_string(),
                        })
                        .cluster("compute".to_string())
                        .cpu(spec(workload.cpu))
                        .memory(spec(workload.memory))
                        .permissions("agent".to_string())
                        .build(),
                ),
            };
            stack.resources.insert(
                workload.id.to_string(),
                ResourceEntry {
                    config,
                    lifecycle: ResourceLifecycle::Live,
                    dependencies: Vec::new(),
                    display_name: None,
                    description: None,
                    remote_access: false,
                    enabled_when: workload.gated.then(|| "enable-extra".to_string()),
                },
            );
        }
        stack
    }

    fn general_pool_errors(stack: &Stack, pool: serde_json::Value) -> Vec<String> {
        let settings: ComputeSettings =
            serde_json::from_value(serde_json::json!({ "pools": { "general": pool } })).unwrap();
        let plan = plan_compute(stack, Platform::Aws, Some(&settings)).unwrap();
        plan.pools
            .into_iter()
            .find(|pool| pool.pool_id == "general")
            .expect("general pool is planned")
            .errors
    }

    fn general_pool_errors_with_gates(
        stack: &Stack,
        pool: serde_json::Value,
        enabled_gates: &[&str],
    ) -> Vec<String> {
        let settings: ComputeSettings =
            serde_json::from_value(serde_json::json!({ "pools": { "general": pool } })).unwrap();
        let daemon_room = DaemonRoom {
            enabled_gates: enabled_gates.iter().map(|gate| gate.to_string()).collect(),
            ..Default::default()
        };
        let plan = plan_compute_with_gates(
            stack,
            Platform::Aws,
            Some(&settings),
            None,
            None,
            Some(&daemon_room),
        )
        .unwrap();
        plan.pools
            .into_iter()
            .find(|pool| pool.pool_id == "general")
            .expect("general pool is planned")
            .errors
    }

    fn fixed(machines: u32, machine: &str) -> serde_json::Value {
        serde_json::json!({ "mode": "fixed", "machines": machines, "machine": machine })
    }

    #[test]
    fn a_machine_that_cannot_hold_its_daemons_and_a_container_replica_is_refused() {
        // 4 vCPU leave 3.50 after the system reserve; the daemon and one api replica need 4.
        let stack = daemon_fit_stack(vec![
            daemon("agent", "2", "1Gi"),
            container("api", "2", "2Gi", 1),
        ]);

        let errors = general_pool_errors(&stack, fixed(2, "m7i.xlarge"));
        assert_eq!(
            errors,
            vec![
                "Pool 'general' needs 4.00 vCPU and 3.0 GiB on each machine (daemons 'agent': 2.00 vCPU, 1.0 GiB; largest container replica 'api': 2.00 vCPU, 2.0 GiB) but machine type m7i.xlarge has 3.50 vCPU and 15.0 GiB after the system reserve. Choose a bigger machine type."
                    .to_string()
            ]
        );
        assert!(general_pool_errors(&stack, fixed(2, "m7i.2xlarge")).is_empty());

        // The automatic plan runs on Graviton, so its list compares the same sizes there.
        let plan = plan_compute(&stack, Platform::Aws, None).unwrap();
        let option = |name: &str| {
            plan.pools[0]
                .machines
                .iter()
                .find(|option| option.machine == name)
                .unwrap_or_else(|| panic!("{name} is listed"))
                .clone()
        };
        let xlarge = option("m7g.xlarge");
        assert!(
            !xlarge.available,
            "the machine list offers what the check refuses"
        );
        assert_eq!(
            xlarge.unavailable_reasons,
            vec![MachineUnavailableReason::Cpu]
        );
        assert!(option("m7g.2xlarge").available);
    }

    #[test]
    fn a_pool_with_only_daemons_needs_room_for_them_on_each_machine() {
        let stack = daemon_fit_stack(vec![
            daemon("agent", "1", "1Gi"),
            daemon("logs", "0.5", "512Mi"),
        ]);
        assert!(general_pool_errors(&stack, fixed(1, "m7i.large")).is_empty());

        let stack = daemon_fit_stack(vec![
            daemon("agent", "1", "1Gi"),
            daemon("logs", "1", "512Mi"),
        ]);
        let errors = general_pool_errors(&stack, fixed(3, "m7i.large"));
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].starts_with("Pool 'general' needs 2.00 vCPU and 1.5 GiB on each machine (daemons 'agent', 'logs': 2.00 vCPU, 1.5 GiB) but machine type m7i.large has 1.50 vCPU"),
            "{errors:?}"
        );
    }

    #[test]
    fn small_daemons_next_to_containers_that_fit_today_stay_accepted() {
        let stack = daemon_fit_stack(vec![
            daemon("agent", "0.25", "256Mi"),
            container("api", "2", "4Gi", 3),
        ]);
        assert!(general_pool_errors(&stack, fixed(2, "m7i.xlarge")).is_empty());
        let plan = plan_compute(&stack, Platform::Aws, None).unwrap();
        assert!(
            plan.pools[0].errors.is_empty(),
            "{:?}",
            plan.pools[0].errors
        );
    }

    /// A settled pool only warns about daemon room on the machine and counts it runs, and keeps
    /// refusing what the fleet and one-replica checks refuse. Any other machine or count is a
    /// change.
    #[test]
    fn a_settled_pool_warns_about_daemon_room_and_still_refuses_a_fleet_too_small() {
        let plan_on = |installed: serde_json::Value, stack: &Stack, pool: serde_json::Value| {
            let settings: ComputeSettings =
                serde_json::from_value(serde_json::json!({ "pools": { "general": pool } }))
                    .unwrap();
            let daemon_room = DaemonRoom {
                settled_pools: [(
                    "general".to_string(),
                    serde_json::from_value(installed).unwrap(),
                )]
                .into(),
                ..Default::default()
            };
            plan_compute_with_gates(
                stack,
                Platform::Aws,
                Some(&settings),
                None,
                None,
                Some(&daemon_room),
            )
            .unwrap()
            .pools
            .into_iter()
            .find(|pool| pool.pool_id == "general")
            .unwrap()
        };
        let plan =
            |stack: &Stack, pool: serde_json::Value| plan_on(fixed(2, "m7i.xlarge"), stack, pool);
        let stack = daemon_fit_stack(vec![
            daemon("agent", "2", "1Gi"),
            container("api", "2", "2Gi", 1),
        ]);
        let pool = plan(&stack, fixed(2, "m7i.xlarge"));
        assert!(pool.errors.is_empty(), "{:?}", pool.errors);
        assert_eq!(pool.warnings.len(), 1, "{:?}", pool.warnings);
        assert!(pool.warnings[0].starts_with("Pool 'general' needs 4.00 vCPU"));

        let pool = plan_on(fixed(2, "m7i.2xlarge"), &stack, fixed(2, "m7i.xlarge"));
        assert_eq!(pool.warnings, Vec::<String>::new());
        assert_eq!(pool.errors.len(), 1, "{:?}", pool.errors);
        assert!(pool.errors[0].starts_with("Pool 'general' needs 4.00 vCPU"));

        // Fewer machines of the same type is a change too.
        let pool = plan_on(fixed(3, "m7i.xlarge"), &stack, fixed(2, "m7i.xlarge"));
        assert_eq!(pool.warnings, Vec::<String>::new());
        assert_eq!(pool.errors.len(), 1, "{:?}", pool.errors);
        assert!(pool.errors[0].starts_with("Pool 'general' needs 4.00 vCPU"));

        // A 3.5 vCPU daemon leaves 4.00 vCPU on each m7i.2xlarge: three machines hold nine 1 vCPU
        // replicas and two do not, though two pass the fleet check, which counts the daemon once.
        let stack = daemon_fit_stack(vec![
            daemon("agent", "3.5", "1Gi"),
            container("api", "1", "1Gi", 9),
        ]);
        let pool = plan_on(fixed(3, "m7i.2xlarge"), &stack, fixed(3, "m7i.2xlarge"));
        assert_eq!(pool.errors, Vec::<String>::new());
        assert_eq!(pool.warnings, Vec::<String>::new());
        let pool = plan_on(fixed(3, "m7i.2xlarge"), &stack, fixed(2, "m7i.2xlarge"));
        assert_eq!(pool.warnings, Vec::<String>::new());
        assert_eq!(pool.errors.len(), 1, "{:?}", pool.errors);
        assert!(
            pool.errors[0].starts_with(
                "Pool 'general' is too small for its containers: 2 x m7i.2xlarge hold 8.00 vCPU"
            ),
            "{:?}",
            pool.errors
        );

        let stack = daemon_fit_stack(vec![
            daemon("agent", "2", "1Gi"),
            container("api", "2", "2Gi", 4),
        ]);
        let pool = plan(&stack, fixed(2, "m7i.xlarge"));
        assert_eq!(pool.warnings, Vec::<String>::new());
        assert_eq!(pool.errors.len(), 1, "{:?}", pool.errors);
        assert!(
            pool.errors[0]
                .starts_with("Pool 'general' is too small for its workloads: 2 x m7i.xlarge"),
            "{:?}",
            pool.errors
        );
    }

    #[test]
    fn a_fleet_with_too_little_room_left_by_its_daemons_is_refused() {
        // Each machine fits the daemon and a replica, and the fleet's total of 7 vCPU holds
        // the 7 vCPU requested. But each machine has 2.50 vCPU left for containers: 5 in all,
        // and the six 1-vCPU api replicas need 6.
        let stack = daemon_fit_stack(vec![
            daemon("agent", "1", "1Gi"),
            container("api", "1", "1Gi", 6),
        ]);
        assert_eq!(
            general_pool_errors(&stack, fixed(2, "m7i.xlarge")),
            vec![
                "Pool 'general' is too small for its containers: 2 x m7i.xlarge hold 5.00 vCPU and 28.0 GiB after the daemons 'agent' on each machine, and the containers request 6.00 vCPU and 6.0 GiB at their desired replica counts. Add machines or choose a bigger machine type."
                    .to_string()
            ]
        );
        assert!(general_pool_errors(&stack, fixed(3, "m7i.xlarge")).is_empty());
    }

    #[test]
    fn a_container_behind_an_input_gate_does_not_count_against_the_daemons() {
        // With 'reports' on, a machine would need 4 vCPU. Without the input values the gate
        // may be off, and the pool schedules without it, so it is not refused.
        let stack = daemon_fit_stack(vec![
            daemon("agent", "2", "1Gi"),
            container("api", "1", "1Gi", 1),
            gated(container("reports", "2", "1Gi", 1)),
        ]);
        assert!(general_pool_errors(&stack, fixed(2, "m7i.xlarge")).is_empty());

        let stack = daemon_fit_stack(vec![
            gated(daemon("agent", "2", "1Gi")),
            container("api", "2", "2Gi", 1),
        ]);
        assert!(general_pool_errors(&stack, fixed(2, "m7i.xlarge")).is_empty());
    }

    #[test]
    fn a_gated_container_counts_against_the_daemons_when_its_gate_is_on() {
        // An ungated daemon next to a container behind a gate that was turned on: each 4 vCPU
        // machine (3.50 after the reserve) would need 4, so the pool is refused.
        let stack = daemon_fit_stack(vec![
            daemon("agent", "2", "1Gi"),
            gated(container("worker", "2", "2Gi", 1)),
        ]);

        assert_eq!(
            general_pool_errors_with_gates(&stack, fixed(2, "m7i.xlarge"), &["enable-extra"]),
            vec![
                "Pool 'general' needs 4.00 vCPU and 3.0 GiB on each machine (daemons 'agent': 2.00 vCPU, 1.0 GiB; largest container replica 'worker': 2.00 vCPU, 2.0 GiB) but machine type m7i.xlarge has 3.50 vCPU and 15.0 GiB after the system reserve. Choose a bigger machine type."
                    .to_string()
            ]
        );
        assert!(
            general_pool_errors_with_gates(&stack, fixed(2, "m7i.2xlarge"), &["enable-extra"])
                .is_empty()
        );
        // Off, or not known yet: the container may not run, so the pool is not refused.
        assert!(general_pool_errors_with_gates(&stack, fixed(2, "m7i.xlarge"), &[]).is_empty());
        assert!(general_pool_errors(&stack, fixed(2, "m7i.xlarge")).is_empty());
    }

    #[test]
    fn a_gated_daemon_counts_on_every_machine_when_its_gate_is_on() {
        let stack = daemon_fit_stack(vec![
            gated(daemon("agent", "2", "1Gi")),
            container("api", "2", "2Gi", 1),
        ]);
        assert_eq!(
            general_pool_errors_with_gates(&stack, fixed(2, "m7i.xlarge"), &["enable-extra"]).len(),
            1
        );
        assert!(general_pool_errors_with_gates(&stack, fixed(2, "m7i.xlarge"), &[]).is_empty());
    }

    #[test]
    fn a_container_with_no_desired_replicas_is_not_the_largest_replica() {
        let stack = daemon_fit_stack(vec![
            daemon("agent", "2", "1Gi"),
            container("api", "1", "1Gi", 1),
            container("batch", "2", "1Gi", 0),
        ]);
        assert!(general_pool_errors(&stack, fixed(2, "m7i.xlarge")).is_empty());
    }

    #[test]
    fn several_containers_need_room_for_the_largest_replica_not_their_sum() {
        // A machine holds the daemon with any one replica (1.5 + 2 = 3.5), so the pool is
        // accepted though the daemon with both replicas (4.5) would not fit one machine.
        // 'jobs' is in another pool, with no daemon, and does not count here.
        let mut stack = daemon_fit_stack(vec![
            daemon("agent", "1.5", "1Gi"),
            container("api", "2", "2Gi", 1),
            container("web", "1", "1Gi", 1),
            container("jobs", "3", "2Gi", 1),
        ]);
        stack
            .resources
            .get_mut("jobs")
            .unwrap()
            .config
            .downcast_mut::<Container>()
            .unwrap()
            .pool = Some("batch".to_string());
        let settings: ComputeSettings = serde_json::from_value(serde_json::json!({
            "pools": {
                "general": fixed(2, "m7i.xlarge"),
                "batch": fixed(1, "m7i.xlarge"),
            }
        }))
        .unwrap();
        let plan = plan_compute(&stack, Platform::Aws, Some(&settings)).unwrap();
        for pool in &plan.pools {
            assert!(
                pool.errors.is_empty(),
                "{}: {:?}",
                pool.pool_id,
                pool.errors
            );
        }
    }

    #[test]
    fn an_autoscaling_pool_is_checked_at_its_largest_fleet() {
        // One machine leaves 2.50 vCPU for four 1-vCPU replicas; the pool scales to three.
        let mut stack = daemon_fit_stack(vec![
            daemon("agent", "1", "1Gi"),
            container("api", "1", "1Gi", 4),
        ]);
        let api = stack
            .resources
            .get_mut("api")
            .unwrap()
            .config
            .downcast_mut::<Container>()
            .unwrap();
        api.replicas = None;
        api.autoscaling = Some(crate::ContainerAutoscaling {
            min: 1,
            desired: 4,
            max: 6,
            target_cpu_percent: None,
            target_memory_percent: None,
            target_http_in_flight_per_replica: None,
            max_http_p95_latency_ms: None,
        });
        let pool =
            serde_json::json!({ "mode": "autoscale", "min": 1, "max": 3, "machine": "m7i.xlarge" });
        assert!(general_pool_errors(&stack, pool).is_empty());
    }

    #[test]
    fn an_automatic_machine_is_picked_with_room_for_the_daemons() {
        let stack = daemon_fit_stack(vec![
            daemon("agent", "2", "1Gi"),
            container("api", "2", "2Gi", 1),
        ]);
        let plan = plan_compute(&stack, Platform::Aws, None).unwrap();
        let pool = &plan.pools[0];
        assert!(pool.errors.is_empty(), "{:?}", pool.errors);
        let machine = pool.selected.machine().expect("a machine is picked");
        let spec = instance_catalog::find_instance_type(Platform::Aws, machine).unwrap();
        assert!(instance_catalog::allocatable_cpu(spec) >= 4.0, "{machine}");
        assert!(
            pool.machines
                .iter()
                .any(|option| option.machine == machine && option.available),
            "the list offers the pick"
        );
    }

    #[test]
    fn a_pool_whose_workloads_ask_for_cpu_that_is_not_a_number_is_refused() {
        let stack = daemon_fit_stack(vec![container("api", "NaN", "2Gi", 1)]);
        let settings: crate::ComputeSettings = serde_json::from_value(serde_json::json!({
            "pools": {"general": {"mode": "fixed", "machines": 1, "machine": "m7g.xlarge"}}
        }))
        .unwrap();
        let plan = plan_compute(&stack, Platform::Aws, Some(&settings));
        assert_eq!(
            plan.map(|plan| plan.pools[0].errors.clone())
                .map_err(|e| e.to_string()),
            Ok(vec!["Pool 'general' is too small for its workloads: 1 x m7g.xlarge has 3.50 vCPU and 15.0 GiB, and the workloads request NaN vCPU and 2.0 GiB at their desired replica counts".to_string()])
        );
    }

    #[test]
    fn an_automatic_pool_whose_daemons_fit_no_automatic_machine_names_them() {
        let stack = daemon_fit_stack(vec![
            daemon("agent", "8", "1Gi"),
            container("api", "8", "2Gi", 1),
        ]);
        let plan = plan_compute(&stack, Platform::Aws, None).expect("the pool is still planned");
        assert_eq!(
            plan.pools[0].errors,
            ["Pool 'general' needs 16.00 vCPU and 3.0 GiB on each machine (daemons 'agent': 8.00 vCPU, 1.0 GiB; largest container replica 'api': 8.00 vCPU, 2.0 GiB) but machine type m7g.4xlarge has 15.50 vCPU and 63.0 GiB after the system reserve. Choose a bigger machine type."]
        );
    }

    #[test]
    fn an_automatic_machine_that_holds_the_daemons_is_kept() {
        // The machine sized for the containers holds the daemon too, so it does not move.
        let stack = daemon_fit_stack(vec![
            daemon("agent", "0.25", "256Mi"),
            container("api", "2", "4Gi", 3),
        ]);
        let plan = plan_compute(&stack, Platform::Aws, None).unwrap();
        assert_eq!(plan.pools[0].selected.machine(), Some("m7g.2xlarge"));
        assert!(plan.pools[0].errors.is_empty());
    }

    #[test]
    fn a_chosen_machine_is_kept_and_reported() {
        // An explicit choice, and an installed pool without a stored choice (which setup
        // passes as its installed machine), is never re-picked; the check reports it.
        let stack = daemon_fit_stack(vec![
            daemon("agent", "2", "1Gi"),
            container("api", "2", "2Gi", 1),
        ]);
        let errors = general_pool_errors(&stack, fixed(2, "m7g.xlarge"));
        assert_eq!(errors.len(), 1, "{errors:?}");
        let settings: ComputeSettings = serde_json::from_value(serde_json::json!({
            "pools": { "general": fixed(2, "m7g.xlarge") }
        }))
        .unwrap();
        let plan = plan_compute(&stack, Platform::Aws, Some(&settings)).unwrap();
        assert_eq!(plan.pools[0].selected.machine(), Some("m7g.xlarge"));
    }
}
