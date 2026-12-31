//! What a destroy that keeps data leaves of the containers' persistent disks.
//!
//! The disks are deleted with their container. While the container's backups are in place, one
//! final snapshot of each disk is taken first and kept until someone deletes it. Both binaries
//! print this report after such a destroy, so its words about kept data hold for disks too.

use alien_core::{ContainerOutputs, StackState, VolumeBackupsState};

/// A container whose disks a destroy replaces by one final snapshot each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptDisks {
    /// The container's id in the stack.
    pub resource_id: String,
    /// How many disks it had.
    pub disks: usize,
}

/// The containers whose disks get a final snapshot, from the state read before teardown.
///
/// Without an active backup schedule no final snapshot is promised, so such a container is not
/// listed.
pub fn kept_disks(stack_state: Option<&StackState>) -> Vec<KeptDisks> {
    let Some(stack_state) = stack_state else {
        return Vec::new();
    };
    let mut kept: Vec<KeptDisks> = stack_state
        .resources
        .iter()
        .filter_map(|(id, resource)| {
            let outputs = resource
                .outputs
                .as_ref()?
                .downcast_ref::<ContainerOutputs>()?;
            let active = outputs
                .volume_backups
                .as_ref()
                .is_some_and(|backups| backups.state == VolumeBackupsState::Active);
            (active && !outputs.volumes.is_empty()).then(|| KeptDisks {
                resource_id: id.clone(),
                disks: outputs.volumes.len(),
            })
        })
        .collect();
    kept.sort_by(|a, b| a.resource_id.cmp(&b.resource_id));
    kept
}

/// The report's lines: one per container.
pub fn kept_disk_lines(kept: &[KeptDisks]) -> Vec<String> {
    kept.iter()
        .map(|container| match container.disks {
            1 => format!("{} (1 snapshot)", container.resource_id),
            disks => format!("{} ({disks} snapshots)", container.resource_id),
        })
        .collect()
}

/// How far the destroy is when the report is printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Teardown {
    /// The command waited for the runtime cleanup: the snapshots are there.
    Finished,
    /// Only the request was accepted. The cleanup runs later, and can still fail.
    Requested,
}

fn heading(teardown: Teardown) -> &'static str {
    match teardown {
        Teardown::Finished => "Container disks are deleted. A final snapshot of each is kept in your cloud account; delete any you no longer need:",
        Teardown::Requested => "Container disks will be deleted, each after a final snapshot that stays in your cloud account. Check the snapshots once the deletion has finished:",
    }
}

/// Prints the report, or nothing when no container had disks.
pub fn print_kept_disks(kept: &[KeptDisks], teardown: Teardown) {
    if kept.is_empty() {
        return;
    }
    println!("{}", heading(teardown));
    for line in kept_disk_lines(kept) {
        println!("  {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::{
        Container, ResourceLifecycle, ResourceOutputs, ResourceStatus, StackResourceState,
    };

    fn state(id: &str, disks: usize, backups: Option<&str>) -> StackState {
        let config: Container = serde_json::from_value(serde_json::json!({
            "id": id,
            "code": { "type": "image", "image": "registry.example.com/db:1" },
            "cpu": { "min": "1", "desired": "1" },
            "memory": { "min": "1Gi", "desired": "1Gi" },
            "ports": [],
            "permissions": "default",
            "links": [],
            "environment": {},
            "persistentStorage": { "size": "10Gi", "mountPath": "/data" },
        }))
        .expect("container config");
        let outputs: ContainerOutputs = serde_json::from_value(serde_json::json!({
            "name": id,
            "status": "running",
            "currentReplicas": disks,
            "desiredReplicas": disks,
            "internalDns": format!("{id}.svc"),
            "replicas": [],
            "volumes": (0..disks)
                .map(|ordinal| serde_json::json!({
                    "ordinal": ordinal, "volumeId": format!("disk-{ordinal}"), "zone": "zone-a"
                }))
                .collect::<Vec<_>>(),
            "volumeBackups": backups.map(|state| serde_json::json!({ "state": state })),
        }))
        .expect("container outputs");
        let mut resource = StackResourceState::new_pending(
            "container".to_string(),
            alien_core::Resource::new(config),
            Some(ResourceLifecycle::Live),
            Vec::new(),
        );
        resource.status = ResourceStatus::Running;
        resource.outputs = Some(ResourceOutputs::new(outputs));
        let mut state = StackState::new(alien_core::Platform::Aws);
        state.resources.insert(id.to_string(), resource);
        state
    }

    #[test]
    fn disks_with_active_backups_are_reported_as_snapshots() {
        for (disks, line) in [(1, "db (1 snapshot)"), (3, "db (3 snapshots)")] {
            let kept = kept_disks(Some(&state("db", disks, Some("active"))));
            assert_eq!(kept_disk_lines(&kept), vec![line.to_string()]);
        }
    }

    #[test]
    fn nothing_is_promised_without_a_final_snapshot() {
        for backups in [None, Some("disabled"), Some("setupRequired")] {
            let kept = kept_disks(Some(&state("db", 1, backups)));
            assert!(kept.is_empty(), "{backups:?}: {kept:?}");
        }
        assert!(kept_disks(Some(&state("db", 0, Some("active")))).is_empty());
        assert!(kept_disks(None).is_empty());
    }
    #[test]
    fn a_requested_delete_promises_no_snapshot_that_exists_already() {
        assert!(heading(Teardown::Requested).contains("will be deleted"));
        assert!(!heading(Teardown::Requested).contains("is kept"));
        assert!(heading(Teardown::Finished).contains("is kept"));
    }
}
