#![cfg(feature = "full-api")]

//! A manager reads a deployment's stored state through the sync list. The item's state
//! properties are raw JSON, like the ones on `Deployment`: a typed copy of the vendored spec
//! would drop a field the spec lacks (the record of the setup a deployment can return to) at
//! decode time, and the manager would then see a deployment with nothing to restore.

use alien_platform_api::types::SyncListResponse;
use serde_json::{json, Value};

fn item(runtime_metadata: Value, stack_state: Value, environment_info: Value) -> Value {
    json!({
        "id": "dep_aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "name": "my-app",
        "purpose": "application",
        "publicSubdomain": null,
        "status": "running",
        "projectId": "prj_1234567890123456789012345678",
        "platform": "aws",
        "deploymentProtocolVersion": 1,
        "deploymentGroupId": "dg_1234567890123456789012345678",
        "environmentInfo": environment_info,
        "stackSettings": {},
        "stackState": stack_state,
        "runtimeMetadata": runtime_metadata,
        "currentReleaseId": "rel_aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "desiredReleaseId": null,
        "releaseChannel": "production",
        "protected": false,
        "signingFingerprint": null,
        "pinnedReleaseId": null,
        "importSource": "cloudformation",
        "setupTarget": "aws",
        "setupFingerprint": "fingerprint",
        "setupFingerprintVersion": 1,
        "retryRequested": false,
        "lastHeartbeatAt": null,
        "error": null,
        "userEnvironmentVariables": null,
        "managementConfig": null,
        "deploymentToken": null,
        "lockedBy": null,
        "lockedAt": null,
        "createdAt": "2026-06-01T00:00:00Z",
        "updatedAt": "2026-06-01T00:00:00Z",
        "managerId": "mgr_aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "workspaceId": "ws_AAAAAAAAAAAAAAAAAAAAAAAA"
    })
}

fn decoded_item(item: Value) -> Value {
    let response: SyncListResponse =
        serde_json::from_value(json!({ "deployments": [item] })).expect("sync list decodes");
    let encoded = serde_json::to_value(&response).expect("sync list encodes");
    encoded["deployments"][0].clone()
}

#[test]
fn sync_list_item_keeps_the_previous_setup_the_spec_does_not_know() {
    let previous_setup = json!({
        "setupTarget": "aws",
        "setupFingerprint": "previous",
        "setupFingerprintVersion": 1,
        "releaseId": "rel_aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "updateReleaseId": "rel_bbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "updateSetupFingerprint": "update",
        "preparedStack": { "id": "app", "resources": {} },
        "recordedAt": "2026-06-01T00:00:00Z",
        "restored": true
    });
    let out = decoded_item(item(
        json!({ "previousSetup": previous_setup, "someFutureKey": { "kept": true } }),
        Value::Null,
        json!({ "platform": "aws", "accountId": "123456789012", "region": "us-east-1" }),
    ));
    assert_eq!(out["runtimeMetadata"]["previousSetup"], previous_setup);
    assert_eq!(
        out["runtimeMetadata"]["someFutureKey"],
        json!({ "kept": true })
    );
}

#[test]
fn sync_list_item_keeps_stack_state_and_environment_info_unchanged() {
    let stack_state = json!({
        "platform": "aws",
        "resourcePrefix": "demo",
        "resources": {},
        "futureStateField": 7
    });
    let environment_info = json!({
        "platform": "aws",
        "accountId": "123456789012",
        "region": "us-east-1",
        "futureEnvironmentField": "x"
    });
    let out = decoded_item(item(
        Value::Null,
        stack_state.clone(),
        environment_info.clone(),
    ));
    assert_eq!(out["stackState"], stack_state);
    assert_eq!(out["environmentInfo"], environment_info);
}

#[test]
fn sync_list_item_keeps_its_other_fields() {
    let source = item(
        Value::Null,
        Value::Null,
        json!({ "platform": "aws", "accountId": "123456789012", "region": "us-east-1" }),
    );
    let out = decoded_item(source.clone());
    for key in [
        "id",
        "name",
        "status",
        "currentReleaseId",
        "importSource",
        "setupTarget",
        "setupFingerprint",
        "setupFingerprintVersion",
        "releaseChannel",
        "managerId",
        "workspaceId",
        "platform",
    ] {
        assert_eq!(out[key], source[key], "{key} round-trips");
    }
}
