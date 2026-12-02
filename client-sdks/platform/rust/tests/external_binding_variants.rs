//! Every `ExternalBinding` variant the spec lists decodes into the generated type and encodes back
//! to the same JSON. The variant list is read from the copied spec, so a variant added by a spec
//! refresh is covered without editing this file, and a variant whose fields the generator drops
//! fails here instead of in a deployment import.

use alien_platform_api::types::ExternalBinding;
use serde_json::{json, Map, Value};

const SPEC: &str = include_str!("../openapi.json");

fn schemas(spec: &Value) -> &Map<String, Value> {
    spec["components"]["schemas"].as_object().unwrap()
}

fn resolve<'a>(schemas: &'a Map<String, Value>, schema: &'a Value) -> &'a Value {
    match schema.get("$ref").and_then(Value::as_str) {
        Some(reference) => {
            let name = reference.rsplit('/').next().unwrap();
            resolve(schemas, &schemas[name])
        }
        None => schema,
    }
}

/// A value for `schema` with every property populated.
fn sample(schemas: &Map<String, Value>, schema: &Value, field: &str) -> Value {
    let schema = resolve(schemas, schema);
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        return values[0].clone();
    }
    if let Some(parts) = schema.get("allOf").and_then(Value::as_array) {
        let mut merged = Map::new();
        for part in parts {
            if let Value::Object(object) = sample(schemas, part, field) {
                merged.extend(object);
            }
        }
        return Value::Object(merged);
    }
    if let Some(options) = ["anyOf", "oneOf"]
        .iter()
        .find_map(|key| schema.get(*key).and_then(Value::as_array))
    {
        // Binding values are a literal, a secret reference or an expression; the plain string
        // option is the one every variant accepts.
        let option = options
            .iter()
            .find(|option| option["type"] == "string" && option.get("nullable").is_none())
            .unwrap_or(&options[0]);
        return sample(schemas, option, field);
    }
    match schema["type"].as_str() {
        Some("string") => json!(format!("demo-{field}")),
        Some("integer") | Some("number") => json!(5432),
        Some("boolean") => json!(true),
        Some("array") => json!([sample(schemas, &schema["items"], field)]),
        Some("object") => {
            let mut object = Map::new();
            for (name, property) in schema["properties"].as_object().into_iter().flatten() {
                object.insert(name.clone(), sample(schemas, property, name));
            }
            Value::Object(object)
        }
        _ => json!(format!("demo-{field}")),
    }
}

fn variant_names(spec: &Value) -> Vec<String> {
    spec["components"]["schemas"]["ExternalBinding"]["oneOf"]
        .as_array()
        .expect("ExternalBinding is a oneOf of its variants")
        .iter()
        .map(|variant| {
            variant["$ref"]
                .as_str()
                .expect("each variant is a named schema")
                .rsplit('/')
                .next()
                .unwrap()
                .to_string()
        })
        .collect()
}

/// The fixture for one variant. `ExternalBindingCustom` takes any extension type, so its
/// discriminators are fixed and its outputs are extra fields.
fn fixture(spec: &Value, name: &str) -> Value {
    let schemas = schemas(spec);
    if name == "ExternalBindingCustom" {
        return json!({ "type": "acme/dns-zone", "service": "route53", "zoneId": "Z1", "nested": { "a": [1, null] } });
    }
    sample(schemas, &schemas[name], name)
}

#[test]
fn every_external_binding_variant_round_trips() {
    let spec: Value = serde_json::from_str(SPEC).unwrap();
    let names = variant_names(&spec);
    assert!(names.len() > 30, "variant list looks wrong: {names:?}");
    for name in &names {
        let value = fixture(&spec, name);
        let decoded: ExternalBinding = serde_json::from_value(value.clone())
            .unwrap_or_else(|error| panic!("{name} does not decode: {error}\n{value}"));
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            value,
            "{name} lost data in the round trip"
        );
    }
}
