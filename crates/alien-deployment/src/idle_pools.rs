//! A pool that declares a minimum of zero runs no machine while everything on it is off.
//!
//! Only the prepared group's minimum changes. The saved compute choice stays, so turning a
//! workload on brings its count back, and the maximum stays, so an update never removes a
//! running machine itself: the cluster drains it once the scheduler finds the pool empty.
//!
//! This runs where an input edit takes effect, after the live declines are stripped. The setup
//! digests are compared before that and include the counts, so the rule must not reach them.

use alien_core::{
    compute_planner::workload_pool, CapacityGroup, CapacityGroupScalePolicy, ComputeCluster,
    Container, Daemon, Platform, Stack, StackState,
};
use std::{borrow::Cow, collections::HashSet};

/// What an update knows about the install it changes.
pub(crate) struct InstalledPools<'a> {
    /// The stack the install last prepared, without the workloads that were off.
    pub stack: &'a Stack,
    /// Every resource of the new target before the ones that are off were stripped.
    pub target_ids: &'a HashSet<String>,
}

/// Lowers the minimum of each idle pool of `target` to zero. A new install passes no
/// `installed`. An installed pool keeps its machine unless this update turned its last workload
/// off or changed its counts. Returns whether any pool changed.
pub(crate) fn lower_idle_pools(
    target: &mut Stack,
    platform: Platform,
    installed: Option<InstalledPools<'_>>,
) -> bool {
    if !matches!(platform, Platform::Aws | Platform::Gcp | Platform::Azure) {
        return false;
    }
    let mut idle = Vec::new();
    for (cluster_id, entry) in &target.resources {
        let Some(cluster) = entry.config.downcast_ref::<ComputeCluster>() else {
            continue;
        };
        for (index, group) in cluster.capacity_groups.iter().enumerate() {
            // Containers created after install land on the dynamic pool, and no stack lists them.
            if group.min_size > 0
                && declares_zero(group)
                && cluster.dynamic_container_pool.as_ref() != Some(&group.group_id)
                && workloads(target, cluster_id, &group.group_id).is_empty()
                && installed
                    .as_ref()
                    .is_none_or(|installed| installed.releases(target, cluster_id, group))
            {
                idle.push((cluster_id.clone(), index));
            }
        }
    }
    for (cluster_id, index) in &idle {
        if let Some(cluster) = target
            .resources
            .get_mut(cluster_id)
            .and_then(|entry| entry.config.downcast_mut::<ComputeCluster>())
        {
            cluster.capacity_groups[*index].min_size = 0;
        }
    }
    !idle.is_empty()
}

/// `installed` with the pools its cluster holds at zero. The first rollout of a registered install
/// lowers only the cluster, and a rollout that fails leaves the stored stack with the counts setup
/// registered: its retry must not start the machine after all.
pub(crate) fn with_pools_at_zero<'a>(
    installed: &'a Stack,
    stack_state: &StackState,
) -> Cow<'a, Stack> {
    let mut installed = Cow::Borrowed(installed);
    for (cluster_id, resource) in &stack_state.resources {
        let Some(cluster) = resource.config.downcast_ref::<ComputeCluster>() else {
            continue;
        };
        for pool in cluster
            .capacity_groups
            .iter()
            .filter(|pool| pool.min_size == 0)
        {
            if let Some(group) = installed
                .to_mut()
                .resources
                .get_mut(cluster_id)
                .and_then(|entry| entry.config.downcast_mut::<ComputeCluster>())
                .and_then(|cluster| {
                    cluster
                        .capacity_groups
                        .iter_mut()
                        .find(|group| group.group_id == pool.group_id)
                })
            {
                group.min_size = 0;
            }
        }
    }
    installed
}

impl InstalledPools<'_> {
    /// Whether this update may take the idle pool's machines away.
    fn releases(&self, target: &Stack, cluster_id: &str, group: &CapacityGroup) -> bool {
        let Some(before) = self
            .stack
            .resources
            .get(cluster_id)
            .and_then(|entry| entry.config.downcast_ref::<ComputeCluster>())
            .and_then(|cluster| {
                cluster
                    .capacity_groups
                    .iter()
                    .find(|before| before.group_id == group.group_id)
            })
        else {
            return true;
        };
        // A release that was never prepared names no machine and says nothing about the counts.
        if before.instance_type.is_none() {
            return false;
        }
        before.min_size == 0
            || (before.min_size, before.max_size) != (group.min_size, group.max_size)
            || workloads(self.stack, cluster_id, &group.group_id)
                .into_iter()
                .any(|id| self.target_ids.contains(id) && !target.resources.contains_key(id))
    }
}

fn declares_zero(group: &CapacityGroup) -> bool {
    match &group.scale_policy {
        Some(CapacityGroupScalePolicy::Fixed { machines }) => machines.min == 0,
        Some(CapacityGroupScalePolicy::Autoscale { min, .. }) => min.min == 0,
        None => false,
    }
}

/// The containers and daemons `stack` places on the pool.
fn workloads<'a>(stack: &'a Stack, cluster_id: &str, pool_id: &str) -> Vec<&'a String> {
    stack
        .resources
        .iter()
        .filter(|(_, entry)| {
            let cluster = entry
                .config
                .downcast_ref::<Container>()
                .and_then(|container| container.cluster.as_deref())
                .or_else(|| {
                    let daemon = entry.config.downcast_ref::<Daemon>()?;
                    daemon.cluster.as_deref()
                });
            cluster == Some(cluster_id)
                && workload_pool(&entry.config).as_deref() == Some(pool_id)
        })
        .map(|(id, _)| id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::{
        ComputeChoiceRange, ContainerCode, DaemonCode, Resource, ResourceEntry, ResourceLifecycle,
        ResourceSpec,
    };

    fn range(min: u32, max: u32) -> ComputeChoiceRange {
        ComputeChoiceRange {
            min,
            max,
            default: min,
        }
    }

    fn fixed(min: u32) -> Option<CapacityGroupScalePolicy> {
        Some(CapacityGroupScalePolicy::Fixed {
            machines: range(min, 5),
        })
    }

    /// A prepared stack: one cluster with the pool "extra", and the named containers on it.
    fn prepared(
        counts: (u32, u32),
        scale_policy: Option<CapacityGroupScalePolicy>,
        on: &[&str],
    ) -> Stack {
        let cluster = ComputeCluster::new("compute".to_string())
            .capacity_group(CapacityGroup {
                group_id: "extra".to_string(),
                instance_type: Some("m7i.large".to_string()),
                profile: None,
                min_size: counts.0,
                max_size: counts.1,
                scale_policy,
                nested_virtualization: None,
                data_disk_gib_range: None,
            })
            .build();
        let mut stack = Stack::new("app".to_string())
            .add(cluster, ResourceLifecycle::Frozen)
            .build();
        for id in on {
            add_container(&mut stack, id, "extra");
        }
        stack
    }

    fn spec(value: &str) -> ResourceSpec {
        ResourceSpec {
            min: value.to_string(),
            desired: value.to_string(),
        }
    }

    fn insert(stack: &mut Stack, id: &str, config: Resource) {
        let entry = ResourceEntry {
            config,
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        };
        stack.resources.insert(id.to_string(), entry);
    }

    fn add_container(stack: &mut Stack, id: &str, pool: &str) {
        let mut container = Container::new(id.to_string())
            .code(ContainerCode::Image {
                image: "example.com/app:latest".to_string(),
            })
            .cpu(spec("1"))
            .memory(spec("1Gi"))
            .permissions("app".to_string())
            .build();
        container.cluster = Some("compute".to_string());
        container.pool = Some(pool.to_string());
        insert(stack, id, Resource::new(container));
    }

    fn counts(stack: &Stack) -> (u32, u32) {
        let cluster = stack.resources["compute"]
            .config
            .downcast_ref::<ComputeCluster>()
            .expect("the cluster");
        let group = &cluster.capacity_groups[0];
        (group.min_size, group.max_size)
    }

    fn new_install(mut target: Stack) -> (u32, u32) {
        lower_idle_pools(&mut target, Platform::Aws, None);
        counts(&target)
    }

    /// Updates `before` to `target`, whose workloads in `off` were just stripped.
    fn update(before: &Stack, mut target: Stack, off: &[&str]) -> (u32, u32) {
        let target_ids: HashSet<String> = target
            .resources
            .keys()
            .cloned()
            .chain(off.iter().map(ToString::to_string))
            .collect();
        let installed = InstalledPools {
            stack: before,
            target_ids: &target_ids,
        };
        lower_idle_pools(&mut target, Platform::Aws, Some(installed));
        counts(&target)
    }

    #[test]
    fn a_new_install_runs_a_machine_only_when_something_is_on() {
        assert_eq!(new_install(prepared((1, 1), fixed(0), &[])), (0, 1));
        assert_eq!(new_install(prepared((1, 1), fixed(0), &["api"])), (1, 1));
        let autoscale = CapacityGroupScalePolicy::Autoscale {
            min: range(0, 3),
            max: range(1, 3),
        };
        assert_eq!(
            new_install(prepared((1, 3), Some(autoscale), &[])),
            (0, 3)
        );
    }

    #[test]
    fn a_daemon_that_is_on_keeps_the_pool() {
        let mut target = prepared((1, 1), fixed(0), &[]);
        let daemon = Daemon::new("agent".to_string())
            .code(DaemonCode::Image {
                image: "example.com/agent:latest".to_string(),
            })
            .cluster("compute".to_string())
            .pool("extra".to_string())
            .cpu(spec("1"))
            .memory(spec("1Gi"))
            .permissions("agent".to_string())
            .build();
        insert(&mut target, "agent", Resource::new(daemon));
        assert_eq!(new_install(target), (1, 1));
    }

    #[test]
    fn a_workload_on_another_pool_does_not_keep_this_one() {
        let mut target = prepared((1, 1), fixed(0), &[]);
        add_container(&mut target, "api", "general");
        assert_eq!(new_install(target), (0, 1));
    }

    #[test]
    fn a_pool_that_did_not_declare_zero_keeps_its_machine() {
        assert_eq!(new_install(prepared((1, 1), fixed(1), &[])), (1, 1));
        assert_eq!(new_install(prepared((1, 1), None, &[])), (1, 1));
    }

    #[test]
    fn the_pool_for_containers_created_later_keeps_its_machine() {
        let mut target = prepared((1, 1), fixed(0), &[]);
        target
            .resources
            .get_mut("compute")
            .and_then(|entry| entry.config.downcast_mut::<ComputeCluster>())
            .expect("the cluster")
            .dynamic_container_pool = Some("extra".to_string());
        assert_eq!(new_install(target), (1, 1));
    }

    #[test]
    fn only_cloud_pools_change() {
        for platform in [Platform::Kubernetes, Platform::Machines, Platform::Local] {
            let mut target = prepared((1, 1), fixed(0), &[]);
            assert!(!lower_idle_pools(&mut target, platform, None));
            assert_eq!(counts(&target), (1, 1));
        }
    }

    #[test]
    fn turning_the_input_off_and_on_takes_the_machine_away_and_brings_it_back() {
        let on = prepared((1, 1), fixed(0), &["api"]);
        assert_eq!(
            update(&on, prepared((1, 1), fixed(0), &[]), &["api"]),
            (0, 1)
        );
        let off = prepared((0, 1), fixed(0), &[]);
        assert_eq!(
            update(&off, prepared((1, 1), fixed(0), &["api"]), &[]),
            (1, 1)
        );
        // One of two workloads is still on.
        let both = prepared((1, 1), fixed(0), &["api", "worker"]);
        assert_eq!(
            update(&both, prepared((1, 1), fixed(0), &["worker"]), &["api"]),
            (1, 1)
        );
    }

    #[test]
    fn a_plain_release_leaves_the_count_as_it_is() {
        // Installed before this rule: the input was off already, and a machine runs.
        let idle = prepared((1, 1), fixed(0), &[]);
        assert_eq!(
            update(&idle, prepared((1, 1), fixed(0), &[]), &["api"]),
            (1, 1)
        );
        let off = prepared((0, 1), fixed(0), &[]);
        assert_eq!(
            update(&off, prepared((1, 1), fixed(0), &[]), &["api"]),
            (0, 1)
        );
        // The release removed the workload; no input changed.
        let on = prepared((1, 1), fixed(0), &["api"]);
        assert_eq!(update(&on, prepared((1, 1), fixed(0), &[]), &[]), (1, 1));
        // The installed stack was never prepared, so its counts are only the declared ones.
        let mut raw = prepared((0, 0), fixed(0), &[]);
        raw.resources
            .get_mut("compute")
            .and_then(|entry| entry.config.downcast_mut::<ComputeCluster>())
            .expect("the cluster")
            .capacity_groups[0]
            .instance_type = None;
        assert_eq!(update(&raw, prepared((1, 1), fixed(0), &[]), &[]), (1, 1));
    }

    #[test]
    fn a_changed_count_or_a_new_pool_applies_the_rule() {
        let idle = prepared((1, 1), fixed(0), &[]);
        assert_eq!(
            update(&idle, prepared((2, 2), fixed(0), &[]), &["api"]),
            (0, 2)
        );
        let without_cluster = Stack::new("app".to_string()).build();
        assert_eq!(
            update(&without_cluster, prepared((1, 1), fixed(0), &[]), &["api"]),
            (0, 1)
        );
    }
}
