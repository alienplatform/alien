//! What a setup update does to resources that hold data.
//!
//! A frozen resource that a release removes is deleted (or abandoned) by the setup update that
//! the customer runs. For resources that hold data that is the most important thing to say
//! before they run it, so it is computed here from the same installed-versus-target comparison
//! the frozen-resource check makes and travels with the setup-required error as data.

use alien_core::{ResourceLifecycle, Stack};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// What the setup update does to the removed resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DataChangeOutcome {
    /// The resource is deleted together with the data in it.
    Deleted,
    /// The resource is kept with its data, but setup no longer manages it: it still bills.
    Kept,
    /// The resource is removed; whether its data survives depends on the cloud.
    Removed,
}

/// One removed frozen resource that holds data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataChange {
    /// The id the installed stack gave the resource.
    pub resource_id: String,
    /// The resource type, such as `postgres` or `storage`.
    pub resource_type: String,
    pub outcome: DataChangeOutcome,
    /// A frozen resource of the same type that this release adds: the removal is probably a
    /// rename, and the data does not move to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub likely_replacement: Option<String>,
}

fn outcome_of(resource_type: &str) -> Option<DataChangeOutcome> {
    match resource_type {
        // The generated templates delete these with the setup update, with no final snapshot.
        "postgres" | "redis" => Some(DataChangeOutcome::Deleted),
        // The generated templates retain the bucket.
        "storage" => Some(DataChangeOutcome::Kept),
        "kv" | "vault" | "key" => Some(DataChangeOutcome::Removed),
        _ => None,
    }
}

/// The data-holding frozen resources of `old` that `new` no longer has.
pub fn frozen_data_changes(old: &Stack, new: &Stack) -> Vec<DataChange> {
    let frozen_ids = |stack: &Stack| -> BTreeSet<String> {
        stack
            .resources()
            .filter(|(_, entry)| entry.lifecycle == ResourceLifecycle::Frozen)
            .map(|(id, _)| id.clone())
            .collect()
    };
    let old_ids = frozen_ids(old);
    let added: Vec<_> = frozen_ids(new)
        .into_iter()
        .filter(|id| !old_ids.contains(id))
        .collect();
    let mut changes = Vec::new();
    for id in old_ids {
        if new.resources.contains_key(&id) {
            continue;
        }
        let Some(entry) = old.resources.get(&id) else {
            continue;
        };
        let resource_type = entry.config.resource_type().to_string();
        let Some(outcome) = outcome_of(&resource_type) else {
            continue;
        };
        let likely_replacement = added
            .iter()
            .find(|candidate| {
                new.resources
                    .get(*candidate)
                    .is_some_and(|e| e.config.resource_type().as_ref() == resource_type.as_str())
            })
            .cloned();
        changes.push(DataChange {
            resource_id: id,
            resource_type,
            outcome,
            likely_replacement,
        });
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::{Postgres, ResourceEntry, Storage};

    fn stack(entries: Vec<(&str, alien_core::Resource)>) -> Stack {
        let mut stack = Stack::new("app".to_string()).build();
        for (id, config) in entries {
            stack.resources.insert(
                id.to_string(),
                ResourceEntry {
                    config,
                    lifecycle: ResourceLifecycle::Frozen,
                    dependencies: Vec::new(),
                    remote_access: false,
                    enabled_when: None,
                    description: None,
                    display_name: None,
                },
            );
        }
        stack
    }

    fn postgres(id: &str) -> alien_core::Resource {
        alien_core::Resource::new(Postgres::new(id.to_string()).build())
    }

    fn storage(id: &str) -> alien_core::Resource {
        alien_core::Resource::new(Storage::new(id.to_string()).build())
    }

    #[test]
    fn a_renamed_postgres_is_a_deleted_database_with_its_likely_replacement() {
        let old = stack(vec![("db", postgres("db"))]);
        let new = stack(vec![("postgres", postgres("postgres"))]);
        assert_eq!(
            frozen_data_changes(&old, &new),
            vec![DataChange {
                resource_id: "db".into(),
                resource_type: "postgres".into(),
                outcome: DataChangeOutcome::Deleted,
                likely_replacement: Some("postgres".into()),
            }]
        );
    }

    #[test]
    fn a_removed_storage_is_kept_and_has_no_replacement() {
        let old = stack(vec![("files", storage("files"))]);
        let new = stack(vec![("db", postgres("db"))]);
        let changes = frozen_data_changes(&old, &new);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].outcome, DataChangeOutcome::Kept);
        assert_eq!(changes[0].likely_replacement, None);
    }

    #[test]
    fn nothing_data_holding_removed_means_no_changes() {
        let old = stack(vec![("db", postgres("db")), ("files", storage("files"))]);
        let new = stack(vec![
            ("db", postgres("db")),
            ("files", storage("files")),
            ("more", storage("more")),
        ]);
        assert!(frozen_data_changes(&old, &new).is_empty());
    }
}
