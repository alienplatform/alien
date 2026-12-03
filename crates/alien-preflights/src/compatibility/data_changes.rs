//! What a setup update does to resources that hold data.
//!
//! A frozen resource that a release removes is deleted (or abandoned) by the setup update that
//! the customer runs. For resources that hold data that is the most important thing to say
//! before they run it, so it is computed here from the same installed-versus-target comparison
//! the frozen-resource check makes and travels with the setup-required error as data.

use alien_core::{ResourceLifecycle, Stack};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// What the setup update does to the removed resource. The engine does not know how setup is
/// applied (CloudFormation, Terraform or Helm) and the generated setups differ per method and
/// cloud, so it only reports the removal; the consumer refines the outcome from the setup method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DataChangeOutcome {
    /// The resource is removed; what happens to its data depends on how setup is applied.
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

/// The resource types that hold data a removal can lose.
fn holds_data(resource_type: &str) -> bool {
    matches!(
        resource_type,
        "postgres" | "redis" | "storage" | "kv" | "vault" | "key" | "experimental/aws-opensearch"
    )
}

fn type_name(resource_type: &str) -> &str {
    match resource_type {
        "postgres" => "Database",
        "redis" => "Cache",
        "storage" => "Storage bucket",
        "kv" => "Key-value store",
        "vault" => "Vault",
        "key" => "Encryption key",
        "experimental/aws-opensearch" => "Search domain",
        other => other,
    }
}

impl DataChange {
    /// One plain sentence on what the update does to this resource and its data.
    pub fn sentence(&self) -> String {
        let name = format!("{} '{}'", type_name(&self.resource_type), self.resource_id);
        let rename = self
            .likely_replacement
            .as_ref()
            .map(|new| {
                format!(
                    " This looks like a rename ('{}' → '{new}'): the data does not move to the new one.",
                    self.resource_id
                )
            })
            .unwrap_or_default();
        match self.outcome {
            DataChangeOutcome::Removed => format!(
                "{name} is removed. What happens to its data depends on how setup is applied: check it before you continue.{rename}"
            ),
        }
    }
}

/// The text that leads a setup-required message when the update removes data: a heading and one
/// line per resource, closed by a blank line, so it reads first and on its own lines.
pub fn data_warning_text(changes: &[DataChange]) -> String {
    if changes.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = changes
        .iter()
        .map(|c| format!("- {}", c.sentence()))
        .collect();
    format!("{DATA_WARNING_HEADING}\n{}\n\n", lines.join("\n"))
}

/// The first line of [`data_warning_text`].
pub const DATA_WARNING_HEADING: &str = "This update removes data resources:";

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
        // Still frozen with the same type: setup keeps it. A resource that went live, or whose
        // id is reused for another type, leaves setup's hands and its data with it.
        let Some(entry) = old.resources.get(&id) else {
            continue;
        };
        let kept_by_setup = new.resources.get(&id).is_some_and(|n| {
            n.lifecycle == ResourceLifecycle::Frozen
                && n.config.resource_type() == entry.config.resource_type()
        });
        if kept_by_setup {
            continue;
        }
        let resource_type = entry.config.resource_type().to_string();
        if !holds_data(&resource_type) {
            continue;
        }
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
            outcome: DataChangeOutcome::Removed,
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
    fn a_renamed_postgres_is_a_removed_database_with_its_likely_replacement() {
        let old = stack(vec![("db", postgres("db"))]);
        let new = stack(vec![("postgres", postgres("postgres"))]);
        assert_eq!(
            frozen_data_changes(&old, &new),
            vec![DataChange {
                resource_id: "db".into(),
                resource_type: "postgres".into(),
                outcome: DataChangeOutcome::Removed,
                likely_replacement: Some("postgres".into()),
            }]
        );
    }

    #[test]
    fn the_warning_text_leads_with_data_loss_on_its_own_lines() {
        let old = stack(vec![("db", postgres("db"))]);
        let new = stack(vec![("postgres", postgres("postgres"))]);
        let text = data_warning_text(&frozen_data_changes(&old, &new));
        assert!(text.starts_with(
            "This update removes data resources:\n- Database 'db' is removed. What happens to its data depends on how setup is applied"
        ));
        assert!(text.contains("the data does not move"));
        assert!(text.ends_with("\n\n"));
        assert_eq!(data_warning_text(&[]), "");
    }

    #[test]
    fn a_removed_storage_has_no_replacement() {
        let old = stack(vec![("files", storage("files"))]);
        let new = stack(vec![("db", postgres("db"))]);
        let changes = frozen_data_changes(&old, &new);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].outcome, DataChangeOutcome::Removed);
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

    #[test]
    fn a_frozen_resource_that_goes_live_or_changes_type_is_a_data_change() {
        let old = stack(vec![("db", postgres("db")), ("files", storage("files"))]);
        let mut new = stack(vec![("db", postgres("db")), ("files", postgres("files"))]);
        new.resources.get_mut("db").unwrap().lifecycle = ResourceLifecycle::Live;
        let ids: Vec<_> = frozen_data_changes(&old, &new)
            .into_iter()
            .map(|c| c.resource_id)
            .collect();
        assert_eq!(ids, vec!["db".to_string(), "files".to_string()]);
    }

    #[test]
    fn a_resource_still_frozen_with_the_same_type_is_not_a_data_change() {
        let old = stack(vec![("db", postgres("db"))]);
        let new = stack(vec![("db", postgres("db"))]);
        assert!(frozen_data_changes(&old, &new).is_empty());
    }
}
