//! Request bodies that carry Alien's own state types. The client sends them to the Platform API
//! as `alien-core` values instead of a generated copy of the vendored spec, so a field that
//! `alien-core` has and the spec lacks is serialized instead of silently dropped.
//!
//! Response properties that carry the same state are left as raw JSON (`serde_json::Value`). A
//! generated response type would drop a field the spec lacks at decode time; raw JSON loses
//! nothing, and the caller decodes each record into `alien-core` itself.

use serde_json::{json, Map, Value};

/// (stub component name, Rust path of the replacement)
pub const CORE_TYPES: &[(&str, &str)] = &[
    ("CoreDeploymentState", "alien_core::DeploymentState"),
    ("CoreRuntimeMetadata", "alien_core::RuntimeMetadata"),
    ("CoreStackState", "alien_core::StackState"),
];

/// (request schema, property, stub component)
const REQUEST_PROPERTIES: &[(&str, &str, &str)] = &[
    ("SyncReconcileRequest", "state", "CoreDeploymentState"),
    (
        "PersistImportedDeploymentRequest",
        "runtimeMetadata",
        "CoreRuntimeMetadata",
    ),
    (
        "PersistImportedDeploymentRequest",
        "stackState",
        "CoreStackState",
    ),
];

/// (response schema, property): kept as raw JSON, wire format unchanged.
const RAW_RESPONSE_PROPERTIES: &[(&str, &str)] = &[
    ("Deployment", "runtimeMetadata"),
    ("Deployment", "stackState"),
    ("Deployment", "environmentInfo"),
    ("SyncAcquireResponseDeployment", "current"),
    ("SyncReconcileResponse", "current"),
];

/// Properties of the sync list's deployment item kept as raw JSON, like `Deployment`'s.
const SYNC_LIST_ITEM_RAW_PROPERTIES: &[&str] =
    &["runtimeMetadata", "stackState", "environmentInfo"];

/// Points the listed request properties at stub components that progenitor replaces with the
/// `alien-core` types. Keeps `nullable` and fails when a listed property is gone, so a spec
/// refresh cannot silently stop the replacement.
pub fn replace_core_types(spec: &mut Value) {
    let schemas = spec["components"]["schemas"]
        .as_object_mut()
        .expect("spec has component schemas");
    for (schema, property, stub) in REQUEST_PROPERTIES {
        let slot = schemas
            .get_mut(*schema)
            .and_then(|s| s.get_mut("properties"))
            .and_then(|p| p.get_mut(*property))
            .unwrap_or_else(|| panic!("{schema}.{property} is missing from the Platform spec"));
        let reference = json!({"$ref": format!("#/components/schemas/{stub}")});
        *slot = if slot.get("nullable") == Some(&json!(true)) {
            json!({"allOf": [reference], "nullable": true})
        } else {
            reference
        };
    }
    for (schema, property) in RAW_RESPONSE_PROPERTIES {
        let slot = schemas
            .get_mut(*schema)
            .and_then(|s| s.get_mut("properties"))
            .and_then(|p| p.get_mut(*property))
            .unwrap_or_else(|| panic!("{schema}.{property} is missing from the Platform spec"));
        *slot = json!({"nullable": true});
    }
    // The sync list's item is an inline copy of the deployment record, so its state properties
    // are kept raw for the same reason.
    for property in SYNC_LIST_ITEM_RAW_PROPERTIES {
        let slot = schemas
            .get_mut("SyncListResponse")
            .and_then(|s| s.get_mut("properties"))
            .and_then(|p| p.get_mut("deployments"))
            .and_then(|d| d.get_mut("items"))
            .and_then(|i| i.get_mut("properties"))
            .and_then(|p| p.get_mut(*property))
            .unwrap_or_else(|| {
                panic!(
                    "SyncListResponse.deployments[].{property} is missing from the Platform spec"
                )
            });
        *slot = json!({"nullable": true});
    }
    for (name, _) in CORE_TYPES {
        schemas.insert(
            (*name).to_string(),
            Value::Object(Map::from_iter([("type".to_string(), json!("object"))])),
        );
    }
}
