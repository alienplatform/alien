//! Request bodies that carry Alien's own state types. The client sends them to the Platform API
//! as `alien-core` values instead of a generated copy of the vendored spec, so a field that
//! `alien-core` has and the spec lacks is serialized instead of silently dropped.
//!
//! Only the properties listed here change, so responses stay generated and lenient.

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
    for (name, _) in CORE_TYPES {
        schemas.insert(
            (*name).to_string(),
            Value::Object(Map::from_iter([("type".to_string(), json!("object"))])),
        );
    }
}
