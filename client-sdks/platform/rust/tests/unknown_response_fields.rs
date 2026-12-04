use alien_platform_api::types::{
    CapabilityMaterialization, DeploymentLinkSetupResponse, ListProjectsResponse, Project,
    ProjectCapabilities,
};
use serde_json::{json, Value};

fn released_models() -> Value {
    json!({
        "enabled": true,
        "allowedProviders": ["anthropic"],
        "requirements": [
            { "publicModelId": "byo/claude-opus-5", "clientApis": ["openai-chat"], "required": true }
        ]
    })
}

// Fields a newer server may add to the strict models object: a top-level field, a new nested
// object, and a field inside an object the client already knows.
fn newer_models() -> Value {
    json!({
        "enabled": true,
        "futureField": "value",
        "allowedProviders": ["anthropic"],
        "futureRouting": { "region": "eu", "fallback": true },
        "requirements": [
            {
                "publicModelId": "byo/claude-opus-5",
                "clientApis": ["openai-chat"],
                "required": true,
                "futureLimit": 100
            }
        ]
    })
}

fn capabilities(models: Value) -> Value {
    json!({ "schemaVersion": 1, "capabilities": { "models": models } })
}

fn project(id: &str, models: Value) -> Value {
    json!({
        "id": id,
        "name": "my-app",
        "createdAt": "2026-09-29T00:00:00Z",
        "workspaceId": "ws_AAAAAAAAAAAAAAAAAAAAAAAA",
        "projectCapabilities": capabilities(models)
    })
}

#[test]
fn decodes_projects_carrying_fields_this_client_does_not_know() {
    let newer = project("prj_aaaaaaaaaaaaaaaaaaaaaaaaaaaa", newer_models());
    let decoded: Project = serde_json::from_value(newer.clone()).expect("project decodes");
    let models = decoded
        .project_capabilities
        .expect("capabilities decode")
        .capabilities
        .models
        .expect("models decode");
    assert_eq!(models.requirements.len(), 1);
    assert_eq!(
        models.requirements[0].public_model_id.as_str(),
        "byo/claude-opus-5"
    );

    serde_json::from_value::<ProjectCapabilities>(capabilities(newer_models()))
        .expect("capabilities decode");

    let page: ListProjectsResponse = serde_json::from_value(json!({
        "items": [project("prj_bbbbbbbbbbbbbbbbbbbbbbbbbbbb", released_models()), newer],
        "nextCursor": null
    }))
    .expect("one newer project does not fail the page");
    assert_eq!(page.items.len(), 2);
}

#[test]
fn decodes_package_types_this_client_does_not_know() {
    let materialization: CapabilityMaterialization = serde_json::from_value(json!({
        "projectCapabilities": capabilities(released_models()),
        "source": {
            "definitionId": "customer-ai",
            "definitionVersion": "1",
            "releaseId": "rel_x"
        },
        "packages": [
            { "type": "sandbox-bundle", "status": "ready" },
            { "type": "future-package-type", "status": "ready" }
        ]
    }))
    .expect("materialization decodes");
    assert_eq!(materialization.packages[1].type_, "future-package-type");

    let setup: DeploymentLinkSetupResponse = serde_json::from_value(json!({
        "activeRelease": null,
        "supportedPlatforms": ["aws", "gcp"],
        "setupItems": ["models"],
        "visiblePackageTypes": ["cloudformation", "future-package-type"],
        "visibleSetupMethods": [],
        "setupPackagesStatus": "ready"
    }))
    .expect("deployment link setup decodes");
    assert_eq!(
        setup.visible_package_types,
        ["cloudformation", "future-package-type"]
    );
}

#[test]
fn decodes_resource_statuses_this_client_does_not_know() {
    let resource: alien_platform_api::types::DeploymentResource = serde_json::from_value(json!({
        "id": "worker",
        "type": "worker",
        "status": "future-status",
        "retryAttempt": 0,
        "error": null
    }))
    .expect("a future resource status decodes");
    assert_eq!(resource.status, "future-status");
}
