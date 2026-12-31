//! Stops a delete that would lose a container's disks, before anything is touched.
//!
//! A container's persistent disks are deleted with it. Its controller first takes one final
//! snapshot of each, but only while the container's backups are in place. Without them the data
//! would go with nobody having asked for that. Stopping inside the controller would be too late:
//! the container is gone by then, and a release that brings it back is ignored while its delete
//! has failed. So the deployment refuses the whole step instead.

use crate::error::{ErrorData, Result};
use alien_core::{
    Container, ContainerOutputs, Platform, ResourceStatus, Stack, StackResourceState, StackState,
    VolumeBackupsState,
};
use alien_error::AlienError;

/// Refuses an update whose release no longer has a container with disks and no working backups.
pub(crate) fn refuse_dropping_disks(state: &StackState, target: &Stack) -> Result<()> {
    let lost = lost_disks(state, |id, resource| {
        // A container whose first create never finished must not hold back the release that
        // corrects it.
        !matches!(
            resource.status,
            ResourceStatus::Pending
                | ResourceStatus::Provisioning
                | ResourceStatus::ProvisionFailed
        ) && target
            .resources
            .get(id)
            .is_none_or(|entry| entry.config.downcast_ref::<Container>().is_none())
    });
    if lost.is_empty() {
        return Ok(());
    }
    Err(AlienError::new(ErrorData::UpdateWouldLoseDisks {
        reasons: reasons(&lost),
        resource_ids: ids(lost),
    }))
}

/// Refuses a delete that keeps data while a container's disks would go without a final snapshot.
pub(crate) fn refuse_deleting_disks(state: &StackState) -> Result<()> {
    let lost = lost_disks(state, |_, _| true);
    if lost.is_empty() {
        return Ok(());
    }
    Err(AlienError::new(ErrorData::DeleteWouldLoseDisks {
        reasons: reasons(&lost),
        resource_ids: ids(lost),
    }))
}

struct LostDisks {
    resource_id: String,
    reason: Reason,
}

enum Reason {
    BackupsOff,
    BackupsNotStarted,
    /// A release took the storage out of the container's configuration. No cloud's controller
    /// applies that, so the disks are still there.
    StorageRemoved,
    /// A container that ran has no outputs to read its disks from.
    DisksUnknown,
}

fn lost_disks(
    state: &StackState,
    concerns: impl Fn(&str, &StackResourceState) -> bool,
) -> Vec<LostDisks> {
    let mut lost: Vec<LostDisks> = state
        .resources
        .iter()
        .filter(|(id, resource)| {
            // Once its own delete has begun, the container is gone and its schedule may be too,
            // after the snapshots were taken. The state doesn't tell the two apart, and stopping
            // there would leave a deployment that can never finish.
            !matches!(
                resource.status,
                ResourceStatus::Deleting | ResourceStatus::DeleteFailed | ResourceStatus::Deleted
            ) && concerns(id, resource)
        })
        .filter_map(|(id, resource)| {
            let reason = lost_because(state.platform, resource)?;
            Some(LostDisks {
                resource_id: id.clone(),
                reason,
            })
        })
        .collect();
    lost.sort_by(|a, b| a.resource_id.cmp(&b.resource_id));
    lost
}

/// Why this container's disks would go without a final snapshot, or nothing when none would.
fn lost_because(platform: Platform, resource: &StackResourceState) -> Option<Reason> {
    let storage = resource
        .config
        .downcast_ref::<Container>()?
        .persistent_storage
        .as_ref();
    let outputs = resource
        .outputs
        .as_ref()
        .and_then(|outputs| outputs.downcast_ref::<ContainerOutputs>());
    let Some(outputs) = outputs else {
        let ran = matches!(
            resource.status,
            ResourceStatus::Running
                | ResourceStatus::Updating
                | ResourceStatus::UpdateFailed
                | ResourceStatus::RefreshFailed
        );
        let cloud = matches!(platform, Platform::Aws | Platform::Gcp | Platform::Azure);
        return (storage.is_some() && ran && cloud).then_some(Reason::DisksUnknown);
    };
    // The disks themselves count, not what the configuration says about them.
    if outputs.volumes.is_empty() {
        return None;
    }
    let Some(storage) = storage else {
        return Some(Reason::StorageRemoved);
    };
    if !storage.backups.enabled {
        return Some(Reason::BackupsOff);
    }
    let active = outputs
        .volume_backups
        .as_ref()
        .is_some_and(|backups| backups.state == VolumeBackupsState::Active);
    (!active).then_some(Reason::BackupsNotStarted)
}

fn reasons(lost: &[LostDisks]) -> String {
    lost.iter()
        .map(|container| {
            let id = &container.resource_id;
            match container.reason {
                Reason::BackupsOff => format!("backups are off for '{id}'"),
                Reason::BackupsNotStarted => format!("backups of '{id}' have not started yet"),
                Reason::StorageRemoved => {
                    format!("the last release took the storage of '{id}' out, and its disks are still there")
                }
                Reason::DisksUnknown => format!("the disks of '{id}' can't be read yet"),
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn ids(lost: Vec<LostDisks>) -> Vec<String> {
    lost.into_iter()
        .map(|container| container.resource_id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::{Resource, ResourceLifecycle, ResourceOutputs};

    fn container(id: &str, backups_on: bool) -> Container {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "code": { "type": "image", "image": "registry.example.com/db:1" },
            "cpu": { "min": "1", "desired": "1" },
            "memory": { "min": "1Gi", "desired": "1Gi" },
            "ports": [],
            "permissions": "default",
            "links": [],
            "environment": {},
            "persistentStorage": {
                "size": "10Gi", "mountPath": "/data", "backups": { "enabled": backups_on }
            },
        }))
        .expect("container config")
    }

    fn state(
        backups_on: bool,
        disks: usize,
        schedule: Option<&str>,
        status: ResourceStatus,
    ) -> StackState {
        let outputs: ContainerOutputs = serde_json::from_value(serde_json::json!({
            "name": "db",
            "status": "running",
            "currentReplicas": disks,
            "desiredReplicas": disks,
            "internalDns": "db.svc",
            "replicas": [],
            "volumes": (0..disks)
                .map(|ordinal| serde_json::json!({
                    "ordinal": ordinal, "volumeId": format!("disk-{ordinal}"), "zone": "zone-a"
                }))
                .collect::<Vec<_>>(),
            "volumeBackups": schedule.map(|state| serde_json::json!({ "state": state })),
        }))
        .expect("container outputs");
        let mut resource = StackResourceState::new_pending(
            "container".to_string(),
            Resource::new(container("db", backups_on)),
            Some(ResourceLifecycle::Live),
            Vec::new(),
        );
        resource.status = status;
        resource.outputs = Some(ResourceOutputs::new(outputs));
        let mut state = StackState::new(Platform::Aws);
        state.resources.insert("db".to_string(), resource);
        state
    }

    fn without_db() -> Stack {
        Stack::new("app".to_string()).build()
    }

    #[test]
    fn a_container_with_disks_and_no_working_backups_stops_both_steps() {
        use ResourceStatus::{RefreshFailed, Running, UpdateFailed};
        for (backups_on, schedule, status, reason) in [
            (false, Some("disabled"), Running, "backups are off for 'db'"),
            // Turned off by an update that hasn't reached the schedule yet.
            (
                false,
                Some("active"),
                UpdateFailed,
                "backups are off for 'db'",
            ),
            (true, None, Running, "backups of 'db' have not started yet"),
            (
                true,
                Some("setupRequired"),
                RefreshFailed,
                "backups of 'db' have not started yet",
            ),
        ] {
            let state = state(backups_on, 1, schedule, status);
            let update = refuse_dropping_disks(&state, &without_db()).unwrap_err();
            assert_eq!(update.code, "UPDATE_WOULD_LOSE_DISKS");
            assert!(update.message.contains(reason), "{}", update.message);
            let delete = refuse_deleting_disks(&state).unwrap_err();
            assert_eq!(delete.code, "DELETE_WOULD_LOSE_DISKS");
            assert!(delete.message.contains(reason), "{}", delete.message);
        }
    }

    #[test]
    fn nothing_to_lose_never_stops_a_step() {
        for (backups_on, disks, schedule) in
            [(true, 2, Some("active")), (false, 0, None), (true, 0, None)]
        {
            let state = state(backups_on, disks, schedule, ResourceStatus::Running);
            refuse_dropping_disks(&state, &without_db()).expect("update");
            refuse_deleting_disks(&state).expect("delete");
        }
    }

    #[test]
    fn a_release_that_keeps_the_container_goes_through() {
        let target = Stack::new("app".to_string())
            .add(container("db", false), ResourceLifecycle::Live)
            .build();
        refuse_dropping_disks(&state(false, 1, None, ResourceStatus::Running), &target)
            .expect("the container stays");
    }

    #[test]
    fn a_container_whose_own_delete_began_can_be_finished() {
        for status in [ResourceStatus::Deleting, ResourceStatus::DeleteFailed] {
            let state = state(true, 1, None, status);
            refuse_dropping_disks(&state, &without_db()).expect("update");
            refuse_deleting_disks(&state).expect("delete");
        }
    }

    #[test]
    fn a_failed_first_create_holds_back_no_release_but_a_delete_asks() {
        let state = state(true, 1, None, ResourceStatus::ProvisionFailed);
        refuse_dropping_disks(&state, &without_db()).expect("update");
        refuse_deleting_disks(&state).unwrap_err();
    }

    /// No controller applies a release that takes the storage out, but the state then says so.
    #[test]
    fn disks_count_also_when_the_configuration_no_longer_names_their_storage() {
        let mut state = state(true, 1, Some("active"), ResourceStatus::UpdateFailed);
        let mut without_storage = container("db", true);
        without_storage.persistent_storage = None;
        state.resources.get_mut("db").unwrap().config = Resource::new(without_storage);
        for error in [
            refuse_dropping_disks(&state, &without_db()).unwrap_err(),
            refuse_deleting_disks(&state).unwrap_err(),
        ] {
            assert!(
                error.message.contains("took the storage of 'db' out"),
                "{}",
                error.message
            );
        }
    }

    #[test]
    fn a_container_that_ran_without_readable_outputs_is_not_taken_for_one_without_disks() {
        let mut state = state(true, 1, Some("active"), ResourceStatus::Running);
        state.resources.get_mut("db").unwrap().outputs = None;
        let error = refuse_deleting_disks(&state).unwrap_err();
        assert!(error.message.contains("can't be read"), "{}", error.message);
        // Its first create stopped before it had anything to list.
        state.resources.get_mut("db").unwrap().status = ResourceStatus::ProvisionFailed;
        refuse_deleting_disks(&state).expect("nothing was made");
    }
}
