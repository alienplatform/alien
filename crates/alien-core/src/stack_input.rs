use serde::{Deserialize, Serialize};

use crate::Platform;

/// Who can provide a stack input value.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub enum StackInputProvider {
    /// Value is provided by the developer before a deployment link is created.
    Developer,
    /// Value is provided by the deployer during setup.
    Deployer,
}

/// Primitive stack input kind.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub enum StackInputKind {
    /// Plain string input.
    String,
    /// Secret string input.
    Secret,
    /// Floating point number input.
    Number,
    /// Integer input.
    Integer,
    /// Boolean input.
    Boolean,
    /// String enum input.
    Enum,
    /// List of strings.
    StringList,
}

/// How a resolved stack input is injected into runtime environment variables.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct StackInputEnvironmentMapping {
    /// Environment variable name.
    pub name: String,
    /// Target resource IDs or patterns. None means every env-capable resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_resources: Option<Vec<String>>,
    /// Whether this env var is plain or secret. Defaults from the input kind.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub var_type: Option<StackInputEnvironmentVariableType>,
}

impl StackInputEnvironmentMapping {
    /// Whether this mapping reaches `resource_id` (see [`environment_variable_applies`]).
    /// Grants that follow from delivery (reading a deployer secret) use this too, so Alien's
    /// own gateway never gets access to an application secret.
    pub fn targets(&self, resource_id: &str) -> bool {
        environment_variable_applies(&self.target_resources, resource_id)
    }

    /// Whether this mapping of an input of kind `kind` produces a secret variable.
    pub fn is_secret(&self, kind: &StackInputKind) -> bool {
        match self.var_type {
            Some(StackInputEnvironmentVariableType::Secret) => true,
            Some(StackInputEnvironmentVariableType::Plain) => false,
            None => *kind == StackInputKind::Secret,
        }
    }

    /// Where this mapping of an input of kind `kind` is delivered.
    pub fn delivery(&self, kind: &StackInputKind) -> EnvironmentDelivery<'_> {
        EnvironmentDelivery {
            name: &self.name,
            target_resources: &self.target_resources,
            secret: self.is_secret(kind),
        }
    }
}

/// Whether an environment variable with these `target_resources` reaches
/// `resource_id`: every resource when unset, else an exact id or a `prefix*`
/// pattern. Env delivery and the permissions that follow from it (such as
/// reading a deployer secret) share this one rule.
pub fn targets_resource(target_resources: &Option<Vec<String>>, resource_id: &str) -> bool {
    match target_resources {
        None => true,
        Some(patterns) => patterns
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => resource_id.starts_with(prefix),
                None => resource_id == pattern,
            }),
    }
}

/// Whether a deployment environment variable with these `target_resources` applies to
/// `resource_id`: its targets match, and the resource is not one Alien adds itself.
///
/// This is the one rule for delivering variables, for the secrets and permissions that
/// follow from them, and for telling an operator what a change restarts. The sandbox egress
/// gateway is Alien's own: its environment is never the application's, not even for a `*`
/// pattern. Its ID is reserved (the sandbox gateway mutation refuses a user resource with
/// it), so the rule needs only the ID.
pub fn environment_variable_applies(
    target_resources: &Option<Vec<String>>,
    resource_id: &str,
) -> bool {
    resource_id != crate::sandbox_egress::SANDBOX_EGRESS_GATEWAY_ID
        && targets_resource(target_resources, resource_id)
}

/// What two `target_resources` lists both reach, as a pattern: an exact id, a
/// `prefix*`, or `*` for every resource. `None` when no resource id can match both.
///
/// Lists that can meet count as meeting, whether or not a resource with such an id exists.
/// `testdata/environment_target_overlap.json` holds the cases.
pub fn shared_target(first: &Option<Vec<String>>, second: &Option<Vec<String>>) -> Option<String> {
    let every = [String::from("*")];
    let first = first.as_deref().unwrap_or(&every);
    let second = second.as_deref().unwrap_or(&every);
    first.iter().find_map(|a| {
        second
            .iter()
            .find_map(|b| match (a.strip_suffix('*'), b.strip_suffix('*')) {
                (None, None) => (a == b).then(|| a.clone()),
                (Some(prefix), None) => b.starts_with(prefix).then(|| b.clone()),
                (None, Some(prefix)) => a.starts_with(prefix).then(|| a.clone()),
                (Some(x), Some(y)) if x.starts_with(y) => Some(a.clone()),
                (Some(x), Some(y)) => y.starts_with(x).then(|| b.clone()),
            })
    })
}

/// Whether `outer` reaches every resource `inner` reaches.
pub fn targets_cover(outer: &Option<Vec<String>>, inner: &Option<Vec<String>>) -> bool {
    let Some(outer) = outer else {
        return true;
    };
    let every = [String::from("*")];
    inner.as_deref().unwrap_or(&every).iter().all(|target| {
        outer.iter().any(|pattern| {
            pattern == target
                || pattern
                    .strip_suffix('*')
                    .is_some_and(|prefix| target.starts_with(prefix))
        })
    })
}

/// Where one environment variable is delivered, without its value.
#[derive(Debug, Clone, Copy)]
pub struct EnvironmentDelivery<'a> {
    pub name: &'a str,
    pub target_resources: &'a Option<Vec<String>>,
    pub secret: bool,
}

impl<'a> From<&'a crate::EnvironmentVariable> for EnvironmentDelivery<'a> {
    fn from(variable: &'a crate::EnvironmentVariable) -> Self {
        Self {
            name: &variable.name,
            target_resources: &variable.target_resources,
            secret: variable.var_type == crate::EnvironmentVariableType::Secret,
        }
    }
}

/// Where two deliveries of one variable name get in each other's way, worded for an error;
/// `None` when every workload gets at most one of them.
///
/// `vault_workers` are the Workers that load their secrets from the deployment's shared
/// vault by variable name (see [`crate::vault_backed_workers`]). Two of them can't have
/// different secrets under one name, even when the targets don't overlap.
pub fn environment_conflict(
    first: EnvironmentDelivery<'_>,
    second: EnvironmentDelivery<'_>,
    vault_workers: &[&str],
) -> Option<String> {
    if first.name != second.name {
        return None;
    }
    if let Some(shared) = shared_target(first.target_resources, second.target_resources) {
        return Some(match shared.strip_suffix('*') {
            Some("") => "every workload".to_string(),
            Some(prefix) => format!("workloads whose name starts with '{prefix}'"),
            None => format!("workload '{shared}'"),
        });
    }
    if !(first.secret && second.secret) {
        return None;
    }
    let reached = |delivery: EnvironmentDelivery<'_>| {
        vault_workers
            .iter()
            .find(|worker| environment_variable_applies(delivery.target_resources, worker))
    };
    let (first, second) = (reached(first)?, reached(second)?);
    Some(format!(
        "Workers '{first}' and '{second}', which read secrets from one shared vault"
    ))
}

/// Environment variable handling for a stack input mapping.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum StackInputEnvironmentVariableType {
    /// Plain value injected directly.
    Plain,
    /// Secret value routed through secret handling.
    Secret,
}

/// Portable stack input validation constraints.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct StackInputValidation {
    /// Minimum string length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_length: Option<u32>,
    /// Maximum string length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u32>,
    /// Portable whole-value regex pattern.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Semantic format hint such as url.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Minimum number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<String>,
    /// Maximum number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<String>,
    /// Allowed string enum values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    /// Minimum string-list items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_items: Option<u32>,
    /// Maximum string-list items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u32>,
}

/// Stack input default value.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase", tag = "type", content = "value")]
pub enum StackInputDefaultValue {
    /// String default.
    String(String),
    /// Number default.
    Number(String),
    /// Boolean default.
    Boolean(bool),
    /// String list default.
    StringList(Vec<String>),
}

/// Shortest value Alien generates for a secret input.
pub const STACK_INPUT_GENERATE_MIN_LENGTH: u32 = 16;
/// Longest value Alien generates for a secret input.
pub const STACK_INPUT_GENERATE_MAX_LENGTH: u32 = 256;

/// Asks Alien to generate a secret input's value.
///
/// The value is an alphanumeric string (`A-Z`, `a-z`, `0-9`), so it is safe in
/// connection strings, command lines and environment variables. It is generated
/// once, when the deployment's input values are first resolved, and then kept
/// with the deployment's other input values.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct StackInputGenerate {
    /// Number of characters to generate.
    pub length: u32,
}

/// A boolean input condition controlling whether another input applies.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct StackInputCondition {
    /// ID of an unconditional boolean input in the same stack.
    pub input: String,
    /// Boolean value for which this input applies.
    pub equals: bool,
}

/// Stack input definition serialized into a release stack.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct StackInputDefinition {
    /// Stable input ID used by CLI/API calls.
    pub id: String,
    /// Input primitive kind.
    pub kind: StackInputKind,
    /// Who can provide this value.
    pub provided_by: Vec<StackInputProvider>,
    /// Whether a resolved value is required before deployment can proceed.
    pub required: bool,
    /// Human-facing field label.
    pub label: String,
    /// Human-facing helper text.
    pub description: String,
    /// Example placeholder shown in UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// Default value for optional/plain inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<StackInputDefaultValue>,
    /// Platforms where this input applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platforms: Option<Vec<Platform>>,
    /// Only applies when the referenced boolean resolves to the given value.
    /// Inactive inputs ignore provided values, validation and environment mappings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<StackInputCondition>,
    /// Portable validation constraints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation: Option<StackInputValidation>,
    /// Alien generates the value when none is provided. Secret,
    /// developer-provided inputs only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generate: Option<StackInputGenerate>,
    /// Runtime env-var mappings for v1 input resolution.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<StackInputEnvironmentMapping>,
}

impl StackInputDefinition {
    /// Whether this input is available on the deployment platform, independently of its base cloud.
    /// Empty scopes retain their legacy all-platform meaning for existing releases.
    /// Build-time checks reject empty scopes in new releases.
    pub fn applies_to(&self, platform: Platform) -> bool {
        self.platforms
            .as_ref()
            .is_none_or(|platforms| platforms.is_empty() || platforms.contains(&platform))
    }

    /// Whether this input applies, using the referenced input's provided value
    /// or boolean default. An off-platform reference resolves to false; an
    /// unanswered reference never matches. Definitions must pass release preflights first.
    pub fn applies(
        &self,
        inputs: &[StackInputDefinition],
        values: &std::collections::HashMap<String, serde_json::Value>,
        platform: Platform,
    ) -> bool {
        if !self.applies_to(platform) {
            return false;
        }
        let Some(condition) = &self.when else {
            return true;
        };
        let Some(reference) = inputs.iter().find(|input| input.id == condition.input) else {
            return false;
        };
        if !reference.applies_to(platform) {
            return !condition.equals;
        }
        let value = match values
            .get(&condition.input)
            .filter(|value| !value.is_null())
        {
            Some(value) => crate::gate_value_as_bool(value),
            None => match reference.default {
                Some(StackInputDefaultValue::Boolean(value)) => Some(value),
                _ => None,
            },
        };
        value == Some(condition.equals)
    }

    /// Whether this input controls any input selected by the caller.
    pub fn controls_input(
        &self,
        inputs: &[StackInputDefinition],
        include: impl Fn(&StackInputDefinition) -> bool,
    ) -> bool {
        inputs.iter().any(|dependent| {
            include(dependent)
                && dependent
                    .when
                    .as_ref()
                    .is_some_and(|when| when.input == self.id)
        })
    }

    /// Whether Alien generates this input's value when none is provided. A
    /// generated input never needs a value from the developer or deployer.
    pub fn is_generated(&self) -> bool {
        self.generate.is_some()
    }

    /// A deployer-provided boolean input, the shape `.enabled(input)` gates
    /// on. With a default the input is optional; without one it is required,
    /// since an unanswered gate would leave the resource's existence
    /// undecided. This is the Rust-side seam gated-stack tests build inputs
    /// with.
    #[doc(hidden)]
    pub fn deployer_boolean(
        id: &str,
        label: &str,
        description: &str,
        default: Option<bool>,
    ) -> Self {
        Self {
            id: id.to_string(),
            kind: StackInputKind::Boolean,
            when: None,
            provided_by: vec![StackInputProvider::Deployer],
            required: default.is_none(),
            label: label.to_string(),
            description: description.to_string(),
            placeholder: None,
            default: default.map(StackInputDefaultValue::Boolean),
            platforms: None,
            validation: None,
            generate: None,
            env: Vec::new(),
        }
    }
}

/// Finds the boolean deployer input a gate references, for render-time
/// re-validation. The compile-time preflight enforces the same two rules;
/// generators repeat them so a caller that renders without preflights cannot
/// ship a template whose gate variable is undeclared or non-boolean.
pub fn find_boolean_gate_input<'a>(
    inputs: &'a [StackInputDefinition],
    input_id: &str,
) -> Result<&'a StackInputDefinition, GateInputIssue> {
    let input = inputs
        .iter()
        .find(|input| input.id == input_id)
        .ok_or(GateInputIssue::Undeclared)?;
    if input.kind != StackInputKind::Boolean {
        return Err(GateInputIssue::NotBoolean(input.kind.clone()));
    }
    Ok(input)
}

/// Why a gate input failed render-time validation; the caller owns the
/// backend-specific error message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateInputIssue {
    /// The stack declares no input with the gate's id.
    Undeclared,
    /// The input exists but is not a boolean.
    NotBoolean(StackInputKind),
}

/// Environment variables produced by stack inputs that declare `env`
/// mappings, from the deployment's input values (or each input's default).
///
/// Only inputs that apply to `platform` count: an input that lists
/// `platforms` without it produces nothing. List values become
/// comma-separated strings. Secret inputs produce secret variables unless the
/// mapping sets a type. Two mappings that give one workload two values of the
/// same variable are rejected.
pub fn resolve_stack_input_environment_variables(
    inputs: &[StackInputDefinition],
    values: &std::collections::HashMap<String, serde_json::Value>,
    platform: Platform,
) -> crate::Result<Vec<crate::EnvironmentVariable>> {
    let mut variables: Vec<crate::EnvironmentVariable> = Vec::new();
    let mut sources: Vec<&str> = Vec::new();
    for input in inputs
        .iter()
        .filter(|input| !input.env.is_empty())
        .filter(|input| input.applies(inputs, values, platform))
    {
        let value = match values.get(&input.id) {
            Some(serde_json::Value::Null) | None => match &input.default {
                Some(default) => default_environment_string(default),
                None => continue,
            },
            Some(value) => environment_string(value),
        };
        for mapping in &input.env {
            let conflict = variables
                .iter()
                .zip(&sources)
                .find_map(|(variable, source)| {
                    environment_conflict(variable.into(), mapping.delivery(&input.kind), &[])
                        .map(|shared| (*source, shared))
                });
            if let Some((source, shared)) = conflict {
                return Err(alien_error::AlienError::new(
                    crate::ErrorData::EnvironmentVariableConflict {
                        variable: mapping.name.clone(),
                        first: format!("stack input '{source}'"),
                        second: format!("stack input '{}'", input.id),
                        shared,
                    },
                ));
            }
            sources.push(&input.id);
            variables.push(crate::EnvironmentVariable {
                name: mapping.name.clone(),
                value: value.clone(),
                var_type: if mapping.is_secret(&input.kind) {
                    crate::EnvironmentVariableType::Secret
                } else {
                    crate::EnvironmentVariableType::Plain
                },
                target_resources: mapping.target_resources.clone(),
            });
        }
    }
    Ok(variables)
}

fn environment_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(value) => value.clone(),
        serde_json::Value::Array(items) => items
            .iter()
            .map(environment_string)
            .collect::<Vec<_>>()
            .join(","),
        other => other.to_string(),
    }
}

fn default_environment_string(default: &StackInputDefaultValue) -> String {
    match default {
        StackInputDefaultValue::String(value) | StackInputDefaultValue::Number(value) => {
            value.clone()
        }
        StackInputDefaultValue::Boolean(value) => value.to_string(),
        StackInputDefaultValue::StringList(values) => values.join(","),
    }
}

#[cfg(test)]
mod environment_tests {
    use std::collections::HashMap;

    use super::*;
    use crate::EnvironmentVariableType;

    #[derive(serde::Deserialize)]
    struct OverlapCase {
        case: String,
        first: Option<Vec<String>>,
        second: Option<Vec<String>>,
        shared: Option<String>,
    }

    #[test]
    fn shared_target_follows_the_overlap_table() {
        let cases: Vec<OverlapCase> =
            serde_json::from_str(include_str!("../testdata/environment_target_overlap.json"))
                .unwrap();
        let ids = ["api", "api-v2", "web", "jobs", "API", "a*i", "ap", "web-1"];
        for case in cases {
            let OverlapCase {
                case,
                first,
                second,
                shared,
            } = case;
            assert_eq!(shared_target(&first, &second), shared, "{case}");
            assert_eq!(shared_target(&second, &first), shared, "{case}, reversed");
            // The rule agrees with the one that delivers variables.
            let delivered_to_both = ids
                .iter()
                .any(|id| targets_resource(&first, id) && targets_resource(&second, id));
            assert_eq!(delivered_to_both, shared.is_some(), "{case}, delivered");
        }
    }

    #[test]
    fn targets_cover_every_workload_of_the_inner_list() {
        let list = |targets: &[&str]| Some(targets.iter().map(|t| t.to_string()).collect());
        for (outer, inner, covered) in [
            (None, None, true),
            (None, list(&["api"]), true),
            (list(&["*"]), None, true),
            (list(&["api"]), None, false),
            (list(&["api*"]), list(&["api", "api-v2*"]), true),
            (list(&["api"]), list(&["api*"]), false),
            (list(&["api"]), list(&["api", "web"]), false),
        ] {
            assert_eq!(
                targets_cover(&outer, &inner),
                covered,
                "{outer:?} {inner:?}"
            );
        }
    }

    #[test]
    fn an_env_mapping_targets_every_resource_or_its_patterns() {
        let mapping = |targets: Option<Vec<&str>>| StackInputEnvironmentMapping {
            name: "API_KEY".to_string(),
            target_resources: targets.map(|t| t.into_iter().map(String::from).collect()),
            var_type: None,
        };

        assert!(mapping(None).targets("api"));
        assert!(mapping(Some(vec!["api"])).targets("api"));
        assert!(!mapping(Some(vec!["api"])).targets("api-worker"));
        assert!(mapping(Some(vec!["api-*"])).targets("api-worker"));
        assert!(!mapping(Some(vec!["api-*"])).targets("web"));
        assert!(mapping(Some(vec!["api-*", "worker"])).targets("worker"));
        assert!(!mapping(Some(vec!["api-*", "worker"])).targets("scheduler"));
        assert!(!mapping(Some(vec![])).targets("api"));
    }

    fn input(id: &str, kind: StackInputKind, env: &str) -> StackInputDefinition {
        StackInputDefinition {
            id: id.to_string(),
            kind,
            when: None,
            provided_by: vec![StackInputProvider::Developer],
            required: false,
            label: id.to_string(),
            description: id.to_string(),
            placeholder: None,
            default: None,
            generate: None,
            platforms: None,
            validation: None,
            env: vec![StackInputEnvironmentMapping {
                name: env.to_string(),
                target_resources: Some(vec!["api".to_string()]),
                var_type: None,
            }],
        }
    }

    #[test]
    fn conditional_environment_uses_provided_boolean_before_default() {
        let toggle = StackInputDefinition::deployer_boolean(
            "enabled",
            "Enabled",
            "Enable snapshots",
            Some(true),
        );
        let mut bucket = input("bucket", StackInputKind::String, "BUCKET");
        bucket.required = true;
        bucket.when = Some(StackInputCondition {
            input: "enabled".into(),
            equals: true,
        });
        bucket.default = Some(StackInputDefaultValue::String("default-bucket".into()));
        let inputs = vec![toggle, bucket];
        for (answer, expected) in [
            (None, Some("default-bucket")),
            (Some(serde_json::json!(true)), Some("default-bucket")),
            (Some(serde_json::json!("true")), Some("default-bucket")),
            (Some(serde_json::json!(false)), None),
            (Some(serde_json::json!("false")), None),
        ] {
            let values = answer
                .map(|value| HashMap::from([("enabled".into(), value)]))
                .unwrap_or_default();
            let env =
                resolve_stack_input_environment_variables(&inputs, &values, Platform::Aws).unwrap();
            assert_eq!(
                env.first().map(|variable| variable.value.as_str()),
                expected
            );
        }
        let values = HashMap::from([
            ("enabled".into(), serde_json::json!(false)),
            ("bucket".into(), serde_json::json!({"invalid": "ignored"})),
        ]);
        assert!(
            resolve_stack_input_environment_variables(&inputs, &values, Platform::Aws)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn conditional_input_requires_an_answer_and_both_platform_scopes() {
        let mut toggle =
            StackInputDefinition::deployer_boolean("enabled", "Enabled", "Enable snapshots", None);
        toggle.platforms = Some(vec![Platform::Aws]);
        let mut bucket = input("bucket", StackInputKind::String, "BUCKET");
        bucket.when = Some(StackInputCondition {
            input: "enabled".into(),
            equals: false,
        });
        let mut inputs = vec![toggle, bucket];
        assert!(!inputs[1].applies(&inputs, &HashMap::new(), Platform::Aws));
        let values = HashMap::from([("enabled".into(), serde_json::json!(false))]);
        assert!(inputs[1].applies(&inputs, &values, Platform::Aws));
        assert!(inputs[1].applies(&inputs, &values, Platform::Kubernetes));
        inputs[1].when.as_mut().unwrap().equals = true;
        assert!(!inputs[1].applies(&inputs, &values, Platform::Kubernetes));
        inputs[0].platforms = Some(vec![]);
        assert!(inputs[0].applies_to(Platform::Aws));
        assert!(!inputs[1].applies(&inputs, &values, Platform::Aws));
        inputs[1].when.as_mut().unwrap().equals = false;
        assert!(inputs[1].applies(&inputs, &values, Platform::Aws));
        inputs[1].platforms = Some(vec![Platform::Kubernetes]);
        assert!(!inputs[1].applies(&inputs, &values, Platform::Aws));
    }

    #[test]
    fn delivery_preserves_stored_values_without_revalidation() {
        for (kind, value, validation) in [
            (
                StackInputKind::Number,
                "1.50",
                serde_json::json!({"min":"10"}),
            ),
            (StackInputKind::Number, "1e3", serde_json::json!({})),
            (
                StackInputKind::Integer,
                "007",
                serde_json::json!({"max":"5"}),
            ),
            (
                StackInputKind::String,
                "not-a-url",
                serde_json::json!({"format":"url"}),
            ),
            (
                StackInputKind::String,
                "",
                serde_json::json!({"minLength":3}),
            ),
        ] {
            let mut stored = input("stored", kind, "STORED");
            stored.required = true;
            stored.validation = Some(serde_json::from_value(validation).unwrap());
            let mut added = input("added", StackInputKind::String, "ADDED");
            added.required = true;
            let values = HashMap::from([("stored".into(), serde_json::json!(value))]);
            let variables =
                resolve_stack_input_environment_variables(&[stored, added], &values, Platform::Aws)
                    .expect("delivery must not revalidate existing deployments");
            assert_eq!(variables.len(), 1);
            assert_eq!(variables[0].name, "STORED");
            assert_eq!(variables[0].value, value);
        }
    }

    #[test]
    fn legacy_empty_platform_list_still_maps_environment() {
        let mut definition = input("region", StackInputKind::String, "REGION");
        definition.platforms = Some(vec![]);
        let values = HashMap::from([("region".into(), serde_json::json!("us-east-1"))]);
        let env = resolve_stack_input_environment_variables(&[definition], &values, Platform::Aws)
            .unwrap();
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].value, "us-east-1");
    }

    #[test]
    fn maps_values_defaults_and_secrecy() {
        let mut region = input("region", StackInputKind::String, "REGION");
        region.default = Some(StackInputDefaultValue::String("eu-west-1".to_string()));
        let inputs = vec![
            input("token", StackInputKind::Secret, "ACCESS_TOKEN"),
            input("zones", StackInputKind::StringList, "ZONES"),
            region,
            input("unset", StackInputKind::String, "UNSET"),
        ];
        let values = HashMap::from([
            ("token".to_string(), serde_json::json!("s3cr3t")),
            ("zones".to_string(), serde_json::json!(["a", "b"])),
        ]);

        let variables =
            resolve_stack_input_environment_variables(&inputs, &values, Platform::Kubernetes)
                .unwrap();

        let by_name: HashMap<_, _> = variables.iter().map(|v| (v.name.as_str(), v)).collect();
        assert_eq!(
            variables.len(),
            3,
            "unset inputs without defaults produce nothing"
        );
        assert_eq!(by_name["ACCESS_TOKEN"].value, "s3cr3t");
        assert_eq!(
            by_name["ACCESS_TOKEN"].var_type,
            EnvironmentVariableType::Secret
        );
        assert_eq!(
            by_name["ACCESS_TOKEN"].target_resources,
            Some(vec!["api".to_string()])
        );
        assert_eq!(by_name["ZONES"].value, "a,b");
        assert_eq!(by_name["ZONES"].var_type, EnvironmentVariableType::Plain);
        assert_eq!(by_name["REGION"].value, "eu-west-1");
    }

    #[test]
    fn rejects_two_inputs_mapped_to_one_variable() {
        let inputs = vec![
            input("a", StackInputKind::String, "SHARED"),
            input("b", StackInputKind::String, "SHARED"),
        ];
        let values = HashMap::from([
            ("a".to_string(), serde_json::json!("1")),
            ("b".to_string(), serde_json::json!("2")),
        ]);
        let error =
            resolve_stack_input_environment_variables(&inputs, &values, Platform::Kubernetes)
                .expect_err("duplicate names must be rejected");
        assert!(error.message.contains("SHARED"));
    }

    #[test]
    fn legacy_empty_platform_scope_preserves_environment_variables() {
        let mut input = input("region", StackInputKind::String, "REGION");
        input.platforms = Some(vec![]);
        input.default = Some(StackInputDefaultValue::String("us-east-1".into()));
        let values = HashMap::from([("region".into(), serde_json::json!("us-west-2"))]);
        let variables =
            resolve_stack_input_environment_variables(&[input], &values, Platform::Aws).unwrap();
        assert_eq!(variables.len(), 1);
        assert_eq!(variables[0].name, "REGION");
        assert_eq!(variables[0].value, "us-west-2");
    }

    #[test]
    fn inputs_for_other_platforms_produce_nothing() {
        // An AWS-only input with a default must not reach a Kubernetes
        // workload, and may share a variable name with a Kubernetes one.
        let mut aws_only = input("aws-region", StackInputKind::String, "REGION");
        aws_only.platforms = Some(vec![Platform::Aws]);
        aws_only.default = Some(StackInputDefaultValue::String("us-east-1".to_string()));
        let mut kubernetes_only = input("zone", StackInputKind::String, "REGION");
        kubernetes_only.platforms = Some(vec![Platform::Kubernetes]);
        let values = HashMap::from([("zone".to_string(), serde_json::json!("rack-7"))]);

        let variables = resolve_stack_input_environment_variables(
            &[aws_only, kubernetes_only],
            &values,
            Platform::Kubernetes,
        )
        .unwrap();

        assert_eq!(variables.len(), 1);
        assert_eq!(variables[0].name, "REGION");
        assert_eq!(variables[0].value, "rack-7");
    }
}

#[cfg(test)]
mod environment_variable_applies_tests {
    use super::*;

    fn targets(patterns: &[&str]) -> Option<Vec<String>> {
        Some(patterns.iter().map(|p| p.to_string()).collect())
    }

    #[test]
    fn the_gateway_never_receives_a_variable() {
        let gateway = crate::sandbox_egress::SANDBOX_EGRESS_GATEWAY_ID;
        for t in [
            None,
            targets(&["*"]),
            targets(&["sandbox-*"]),
            targets(&[gateway]),
        ] {
            assert!(!environment_variable_applies(&t, gateway), "{t:?}");
        }
    }

    #[test]
    fn other_resources_follow_their_targets() {
        assert!(environment_variable_applies(&None, "backend"));
        assert!(environment_variable_applies(&targets(&["*"]), "backend"));
        assert!(environment_variable_applies(
            &targets(&["back*"]),
            "backend"
        ));
        assert!(environment_variable_applies(
            &targets(&["backend"]),
            "backend"
        ));
        assert!(!environment_variable_applies(
            &targets(&["redis"]),
            "backend"
        ));
        assert!(!environment_variable_applies(&targets(&[]), "backend"));
    }

    /// Grants that follow delivery (reading a deployer secret) use the same rule, so the
    /// gateway gets no access to an application secret even when a mapping names it.
    #[test]
    fn a_mapping_never_grants_the_gateway() {
        let gateway = crate::sandbox_egress::SANDBOX_EGRESS_GATEWAY_ID;
        for target_resources in [None, targets(&["*"]), targets(&[gateway])] {
            let reaches_backend = target_resources != targets(&[gateway]);
            let mapping = StackInputEnvironmentMapping {
                name: "API_KEY".to_string(),
                target_resources,
                var_type: None,
            };
            assert!(!mapping.targets(gateway));
            assert_eq!(mapping.targets("backend"), reaches_backend);
        }
    }
}

/// The answers a deployment gives to a stack's inputs, with each input's declared default
/// behind them. Resources that name an input read their value through this.
#[derive(Debug, Clone, Copy)]
pub struct InputAnswers<'a> {
    definitions: &'a [StackInputDefinition],
    values: &'a std::collections::HashMap<String, serde_json::Value>,
}

impl<'a> InputAnswers<'a> {
    pub fn new(
        definitions: &'a [StackInputDefinition],
        values: &'a std::collections::HashMap<String, serde_json::Value>,
    ) -> Self {
        Self {
            definitions,
            values,
        }
    }

    /// The string list a deployment resolves for input `id`: its answer (a list, or a
    /// comma-separated string), else the declared default, else empty. Entries are trimmed
    /// and blanks dropped. `None` when the stack declares no input `id`.
    pub fn string_list(&self, id: &str) -> Option<Vec<String>> {
        let definition = self.definitions.iter().find(|input| input.id == id)?;
        let entries: Vec<String> = match self.values.get(id) {
            Some(serde_json::Value::Array(items)) => items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect(),
            Some(serde_json::Value::String(text)) => text.split(',').map(str::to_string).collect(),
            Some(serde_json::Value::Null) | None => match &definition.default {
                Some(StackInputDefaultValue::StringList(items)) => items.clone(),
                Some(StackInputDefaultValue::String(text)) => {
                    text.split(',').map(str::to_string).collect()
                }
                _ => Vec::new(),
            },
            Some(_) => Vec::new(),
        };
        Some(
            entries
                .into_iter()
                .map(|entry| entry.trim().to_string())
                .filter(|entry| !entry.is_empty())
                .collect(),
        )
    }
}
