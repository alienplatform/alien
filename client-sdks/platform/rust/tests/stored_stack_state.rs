// The responses carry stack state as raw JSON, so the type that reads it is alien-core's.
use alien_core::StackState as DeploymentStackState;
use serde_json::{json, Value};

fn stored_state(lifecycle: Value, controller_platform: Value) -> Value {
    json!({
        "platform": "aws",
        "resourcePrefix": "demo",
        "resources": {
            "archive": {
                "type": "storage",
                "config": { "id": "archive", "type": "storage" },
                "status": "running",
                "lifecycle": lifecycle,
                "controllerPlatform": controller_platform
            }
        }
    })
}

#[test]
fn stored_resource_scalar_enums_reject_malformed_values() {
    // The fixture itself is valid, so each failure below comes from the malformed field alone.
    serde_json::from_value::<DeploymentStackState>(stored_state(json!("frozen"), json!("aws")))
        .expect("the unmodified fixture reads");
    for field in ["lifecycle", "controllerPlatform"] {
        for invalid in [
            json!("unknown"),
            json!({}),
            json!(true),
            json!(42),
            json!([]),
        ] {
            let mut state = stored_state(json!("frozen"), json!("aws"));
            state["resources"]["archive"][field] = invalid;
            assert!(
                serde_json::from_value::<Option<DeploymentStackState>>(state).is_err(),
                "invalid {field} must fail"
            );
        }
    }
}

#[test]
fn empty_or_null_stored_stack_state_remains_readable() {
    for stack in [
        Value::Null,
        json!({ "platform": "aws", "resourcePrefix": "demo", "resources": {} }),
    ] {
        let state: Option<DeploymentStackState> = serde_json::from_value(stack.clone()).unwrap();
        let encoded = serde_json::to_value(state).unwrap();
        assert_eq!(encoded, stack);
    }
}

#[test]
fn stored_node_and_workload_permission_configs_roundtrip_without_projection() {
    let permission_set = json!({
        "id": "storage/data-read",
        "description": "Read storage objects",
        "platforms": {
            "aws": [{
                "grant": { "actions": ["s3:GetObject", "s3:ListBucket"] },
                "binding": {
                    "resource": {
                        "resources": ["arn:aws:s3:::${resourceName}", "arn:aws:s3:::${resourceName}/*"]
                    }
                }
            }]
        }
    });
    let observer = json!({
        "id": "observer", "type": "daemon",
        "cluster": "compute",
        "links": [{ "type": "storage", "id": "objects" }],
        "code": { "type": "image", "image": "example:latest" },
        "cpu": { "min": "1", "desired": "1" },
        "memory": { "min": "1Gi", "desired": "1Gi" },
        "environment": { "MODE": "observe" },
        "commandsEnabled": false
    });
    let mut reader = observer.clone();
    reader["id"] = json!("reader");
    reader["permissions"] = json!("reader");
    let configs = [
        json!({
            "id": "compute", "type": "compute-cluster", "capacityGroups": [],
            "nodePermissions": { "objects": [permission_set.clone()] },
            "nodePermissionsPlatforms": ["aws"]
        }),
        json!({
            "id": "reader-sa", "type": "service-account", "stackPermissionSets": [],
            "resourcePermissionSets": { "objects": [permission_set] }
        }),
        observer,
        reader,
    ];
    let mut original = json!({ "platform": "aws", "resourcePrefix": "demo", "resources": {} });
    for config in &configs {
        let id = config["id"].as_str().unwrap();
        original["resources"][id] = json!({
            "type": config["type"], "config": config,
            "status": "running", "lifecycle": "frozen", "controllerPlatform": "aws"
        });
    }
    // Configuration stays opaque at this boundary; preparation validates its semantics.
    let decoded: DeploymentStackState = serde_json::from_value(original.clone()).unwrap();
    let encoded = serde_json::to_value(decoded).unwrap();
    assert_eq!(
        encoded["resources"].as_object().unwrap().len(),
        configs.len()
    );
    for config in &configs {
        let id = config["id"].as_str().unwrap();
        let resource = &encoded["resources"][id];
        assert_eq!(
            &resource["config"], config,
            "complete configuration for {id}"
        );
        assert_eq!(resource["type"], config["type"]);
        assert_eq!(resource["status"], "running");
        assert_eq!(resource["lifecycle"], "frozen");
        assert_eq!(resource["controllerPlatform"], "aws");
    }
    for field in ["status", "lifecycle"] {
        let mut malformed = original.clone();
        malformed["resources"]["compute"][field] = json!("unknown");
        assert!(serde_json::from_value::<DeploymentStackState>(malformed).is_err());
    }
}
