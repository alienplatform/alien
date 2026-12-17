use std::collections::{HashMap, HashSet};

use alien_error::AlienError;

use crate::error::Result;
use crate::{CheckResult, CompileTimeCheck};
use alien_core::{
    environment_conflict, is_deployer_secret_input, shared_target, vault_backed_workers, Container,
    Daemon, ErrorData, Platform, Stack, StackInputDefaultValue, StackInputDefinition,
    StackInputGenerate, StackInputKind, StackInputProvider, StackInputValidation, Worker,
    STACK_INPUT_GENERATE_MAX_LENGTH, STACK_INPUT_GENERATE_MIN_LENGTH,
};

/// Validates stack input definitions before release/package generation.
pub struct StackInputsDefinitionCheck;

#[async_trait::async_trait]
impl CompileTimeCheck for StackInputsDefinitionCheck {
    fn description(&self) -> &'static str {
        "Stack inputs must be portable, well-described, and resolvable to env-capable resources"
    }

    fn should_run(&self, stack: &Stack, _platform: Platform) -> bool {
        !stack.inputs().is_empty()
    }

    async fn check(&self, stack: &Stack, _platform: Platform) -> Result<CheckResult> {
        let mut errors = Vec::new();
        let mut ids = HashSet::new();
        let mut deployer_secret_keys = HashMap::new();

        for input in stack.inputs() {
            validate_input(input, stack, &mut ids, &mut errors);
            // Each deployer secret owns one slot in the deployer-secrets vault; two
            // inputs sharing a slot would read each other's value.
            if alien_core::is_deployer_secret_input(input) {
                let key = alien_core::deployer_secret_vault_key(&input.id);
                if let Some(other) = deployer_secret_keys.insert(key.clone(), input.id.as_str()) {
                    errors.push(format!(
                        "Stack input '{}': deployer secrets '{other}' and '{}' both use the \
                         deployer-secrets vault key '{key}'; rename one so each has its own slot",
                        input.id, input.id
                    ));
                }
            }
        }

        if errors.is_empty() {
            Ok(CheckResult::success())
        } else {
            Ok(CheckResult::failed(errors))
        }
    }
}

/// New releases must name at least one platform when restricting an input's scope.
/// Released stacks retain the legacy meaning of an empty list on deployment/render paths.
pub struct StackInputPlatformsCheck;

#[async_trait::async_trait]
impl CompileTimeCheck for StackInputPlatformsCheck {
    fn description(&self) -> &'static str {
        "Stack input platform scopes must not be empty in new releases"
    }

    fn should_run(&self, stack: &Stack, _platform: Platform) -> bool {
        !stack.inputs().is_empty()
    }

    async fn check(&self, stack: &Stack, _platform: Platform) -> Result<CheckResult> {
        let mut result = CheckResult::success();
        for input in stack.inputs() {
            if input.platforms.as_ref().is_some_and(Vec::is_empty) {
                result.add_error(format!(
                    "Stack input '{}': platforms must include at least one platform; omit platforms to allow all platforms",
                    input.id
                ));
            }
        }
        Ok(result)
    }
}

/// New releases must not give one workload two values of an environment variable.
/// Stacks released before this check keep deploying; there the deployment shows the conflict.
pub struct StackInputEnvironmentConflictsCheck;

#[async_trait::async_trait]
impl CompileTimeCheck for StackInputEnvironmentConflictsCheck {
    fn description(&self) -> &'static str {
        "Stack inputs must not set one environment variable twice on a workload"
    }

    fn should_run(&self, stack: &Stack, _platform: Platform) -> bool {
        !stack.inputs().is_empty()
    }

    async fn check(&self, stack: &Stack, platform: Platform) -> Result<CheckResult> {
        let vault_workers = vault_backed_workers(stack, platform);
        let mappings: Vec<_> = stack
            .inputs()
            .iter()
            .filter(|input| input.applies_to(platform))
            .flat_map(|input| input.env.iter().map(move |mapping| (input, mapping)))
            .collect();
        let mut result = CheckResult::success();
        for (index, (first, first_mapping)) in mappings.iter().enumerate() {
            for (second, second_mapping) in &mappings[index + 1..] {
                if never_apply_together(first, second) {
                    continue;
                }
                // One input has one value, and a value the deployer stores has its own entry.
                let one_vault_entry = first.id != second.id
                    && ![first, second].iter().any(|input| only_deployer(input));
                let Some(shared) = environment_conflict(
                    first_mapping.delivery(&first.kind),
                    second_mapping.delivery(&second.kind),
                    if one_vault_entry { &vault_workers } else { &[] },
                ) else {
                    continue;
                };
                let conflict = AlienError::new(ErrorData::EnvironmentVariableConflict {
                    variable: first_mapping.name.clone(),
                    first: format!("stack input '{}'", first.id),
                    second: format!("stack input '{}'", second.id),
                    shared,
                })
                .message;
                // Two optional inputs may be alternatives, of which a deployment answers one, and
                // separate targets only conflict when no deployer stores the secret.
                let overlap = shared_target(
                    &first_mapping.target_resources,
                    &second_mapping.target_resources,
                )
                .is_some();
                let may_be_stored = [first, second]
                    .iter()
                    .any(|input| is_deployer_secret_input(input));
                if always_has_value(first)
                    && always_has_value(second)
                    && (overlap || !may_be_stored)
                {
                    result.add_error(conflict);
                } else {
                    result.add_warning(format!(
                        "{conflict}. A deployment that gets both values from Alien is refused or runs without them"
                    ));
                }
            }
        }
        Ok(result)
    }
}

fn never_apply_together(first: &StackInputDefinition, second: &StackInputDefinition) -> bool {
    matches!(
        (&first.when, &second.when),
        (Some(a), Some(b)) if a.input == b.input && a.equals != b.equals
    )
}

/// Whether the input's secret always comes from the deployer's own vault, by the input's id.
fn only_deployer(input: &StackInputDefinition) -> bool {
    is_deployer_secret_input(input) && input.provided_by.len() == 1
}

/// Whether the input has a value on every deployment it applies to.
fn always_has_value(input: &StackInputDefinition) -> bool {
    input.required || input.default.is_some() || input.is_generated()
}

fn validate_input(
    input: &StackInputDefinition,
    stack: &Stack,
    ids: &mut HashSet<String>,
    errors: &mut Vec<String>,
) {
    if let Err(reason) = validate_input_id(&input.id) {
        errors.push(format!("Stack input '{}': {}", input.id, reason));
    }

    let normalized_id = input.id.to_ascii_lowercase();
    if !ids.insert(normalized_id) {
        errors.push(format!(
            "Stack input '{}': input ids must be unique after case normalization",
            input.id
        ));
    }

    if let Some(condition) = &input.when {
        if input.generate.is_some() {
            errors.push(format!(
                "Stack input '{}': when cannot be combined with generate",
                input.id
            ));
        }
        let reason =
            if condition.input == input.id {
                Some("when cannot reference the input itself")
            } else {
                match stack
                .inputs()
                .iter()
                .find(|reference| reference.id == condition.input)
            {
                None => Some("when references an unknown input"),
                Some(reference) if reference.kind != StackInputKind::Boolean => {
                    Some("when must reference a boolean input")
                }
                Some(reference) if reference.when.is_some() => Some(
                    "when must reference an unconditional input; chains and cycles are unsupported",
                ),
                Some(reference)
                    if input.provided_by.contains(&StackInputProvider::Deployer)
                        && !reference.provided_by.contains(&StackInputProvider::Deployer) =>
                {
                    Some("when on a deployer input must reference a deployer-provided boolean")
                }
                Some(_) => None,
            }
            };
        if let Some(reason) = reason {
            errors.push(format!(
                "Stack input '{}': {} ('{}')",
                input.id, reason, condition.input
            ));
        }
    }

    if input.provided_by.is_empty() {
        errors.push(format!(
            "Stack input '{}': providedBy must include at least one provider",
            input.id
        ));
    }

    if input.label.trim().is_empty() {
        errors.push(format!("Stack input '{}': label is required", input.id));
    }

    if input.required && input.description.trim().is_empty() {
        errors.push(format!(
            "Stack input '{}': description is required for required inputs",
            input.id
        ));
    }

    if input.kind == StackInputKind::Secret && input.default.is_some() {
        errors.push(format!(
            "Stack input '{}': secret inputs cannot declare defaults",
            input.id
        ));
    }

    if let Some(default) = &input.default {
        validate_default_matches_kind(input, default, errors);
    }

    if let Some(validation) = &input.validation {
        validate_constraints(input, validation, errors);
    }

    if let Some(generate) = &input.generate {
        validate_generate(input, generate, errors);
    }

    for mapping in &input.env {
        validate_env_name(&input.id, &mapping.name, errors);

        if let Some(target_resources) = &mapping.target_resources {
            if target_resources.is_empty() {
                errors.push(format!(
                    "Stack input '{}': env mapping '{}' has an empty targetResources list; omit targetResources to target every env-capable resource",
                    input.id, mapping.name
                ));
            }

            for target in target_resources {
                if target.contains('*') {
                    continue;
                }

                match stack.resources().find(|(id, _)| id.as_str() == target.as_str()) {
                    Some((_, entry)) if is_env_capable_resource(&entry.config.resource_type()) => {}
                    Some((_, entry)) => errors.push(format!(
                        "Stack input '{}': env mapping '{}' targets resource '{}' of type '{}', which does not support runtime environment variables",
                        input.id,
                        mapping.name,
                        target,
                        entry.config.resource_type()
                    )),
                    None => errors.push(format!(
                        "Stack input '{}': env mapping '{}' targets unknown resource '{}'",
                        input.id, mapping.name, target
                    )),
                }
            }
        }
    }
}

fn validate_input_id(id: &str) -> std::result::Result<(), &'static str> {
    if id.is_empty() {
        return Err("id must not be empty");
    }

    let first = id.as_bytes()[0];
    if !first.is_ascii_alphabetic() && first != b'_' {
        return Err("id must start with a letter or underscore");
    }

    if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("id must contain only letters, digits, and underscores");
    }

    if id.bytes().all(|b| !b.is_ascii_lowercase()) {
        return Err("id must not be all-caps env-var style");
    }

    Ok(())
}

fn validate_default_matches_kind(
    input: &StackInputDefinition,
    default: &StackInputDefaultValue,
    errors: &mut Vec<String>,
) {
    let valid = matches!(
        (&input.kind, default),
        (StackInputKind::String, StackInputDefaultValue::String(_))
            | (StackInputKind::Secret, StackInputDefaultValue::String(_))
            | (StackInputKind::Enum, StackInputDefaultValue::String(_))
            | (StackInputKind::Number, StackInputDefaultValue::Number(_))
            | (StackInputKind::Integer, StackInputDefaultValue::Number(_))
            | (StackInputKind::Boolean, StackInputDefaultValue::Boolean(_))
            | (
                StackInputKind::StringList,
                StackInputDefaultValue::StringList(_)
            )
    );

    if !valid {
        errors.push(format!(
            "Stack input '{}': default value does not match input kind",
            input.id
        ));
    }
}

fn validate_constraints(
    input: &StackInputDefinition,
    validation: &StackInputValidation,
    errors: &mut Vec<String>,
) {
    if let (Some(min), Some(max)) = (validation.min_length, validation.max_length) {
        if min > max {
            errors.push(format!(
                "Stack input '{}': minLength must be less than or equal to maxLength",
                input.id
            ));
        }
    }

    if let (Some(min), Some(max)) = (validation.min_items, validation.max_items) {
        if min > max {
            errors.push(format!(
                "Stack input '{}': minItems must be less than or equal to maxItems",
                input.id
            ));
        }
    }

    if matches!(input.kind, StackInputKind::Enum) {
        match validation.values.as_ref() {
            Some(values) if !values.is_empty() => {}
            _ => errors.push(format!(
                "Stack input '{}': enum inputs require at least one value",
                input.id
            )),
        }
    }

    if let Some(pattern) = &validation.pattern {
        if let Err(reason) = validate_portable_pattern(pattern) {
            errors.push(format!(
                "Stack input '{}': pattern '{}' is not portable: {}",
                input.id, pattern, reason
            ));
        }
    }
}

fn validate_generate(
    input: &StackInputDefinition,
    generate: &StackInputGenerate,
    errors: &mut Vec<String>,
) {
    if input.kind != StackInputKind::Secret {
        errors.push(format!(
            "Stack input '{}': generate is only supported on secret inputs",
            input.id
        ));
    }

    if input.default.is_some() {
        errors.push(format!(
            "Stack input '{}': generate cannot be combined with a default",
            input.id
        ));
    }

    if input.provided_by != [StackInputProvider::Developer] {
        errors.push(format!(
            "Stack input '{}': generated inputs must be providedBy 'developer' only; Alien supplies the value, so the deployer is never asked for it",
            input.id
        ));
    }

    if !(STACK_INPUT_GENERATE_MIN_LENGTH..=STACK_INPUT_GENERATE_MAX_LENGTH)
        .contains(&generate.length)
    {
        errors.push(format!(
            "Stack input '{}': generate.length must be between {} and {}, got {}",
            input.id,
            STACK_INPUT_GENERATE_MIN_LENGTH,
            STACK_INPUT_GENERATE_MAX_LENGTH,
            generate.length
        ));
    }

    let Some(validation) = &input.validation else {
        return;
    };

    if validation.pattern.is_some() || validation.format.is_some() {
        errors.push(format!(
            "Stack input '{}': generate cannot be combined with pattern or format; generated values are alphanumeric",
            input.id
        ));
    }

    let below_min = validation
        .min_length
        .is_some_and(|min| generate.length < min);
    let above_max = validation
        .max_length
        .is_some_and(|max| generate.length > max);
    if below_min || above_max {
        errors.push(format!(
            "Stack input '{}': generate.length {} is outside the input's minLength/maxLength",
            input.id, generate.length
        ));
    }
}

fn validate_env_name(input_id: &str, name: &str, errors: &mut Vec<String>) {
    if name.is_empty() {
        errors.push(format!(
            "Stack input '{}': env name must not be empty",
            input_id
        ));
        return;
    }

    let first = name.as_bytes()[0];
    if !first.is_ascii_uppercase() && first != b'_' {
        errors.push(format!(
            "Stack input '{}': env name '{}' must start with an uppercase letter or underscore",
            input_id, name
        ));
    }

    if !name
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        errors.push(format!(
            "Stack input '{}': env name '{}' must contain only uppercase letters, digits, and underscores",
            input_id, name
        ));
    }
}

fn is_env_capable_resource(resource_type: &alien_core::ResourceType) -> bool {
    *resource_type == Worker::RESOURCE_TYPE
        || *resource_type == Container::RESOURCE_TYPE
        || *resource_type == Daemon::RESOURCE_TYPE
}

fn validate_portable_pattern(pattern: &str) -> std::result::Result<(), &'static str> {
    if pattern.is_empty() {
        return Err("pattern must not be empty");
    }

    if pattern.starts_with('/') && pattern.ends_with('/') && pattern.len() > 1 {
        return Err("regex delimiters are not allowed");
    }

    let bytes = pattern.as_bytes();
    let mut index = 0;
    let mut class_depth = 0;
    let mut group_depth = 0;

    while index < bytes.len() {
        let current = bytes[index];

        if current == b'\\' {
            let Some(next) = bytes.get(index + 1).copied() else {
                return Err("trailing escape is not allowed");
            };
            if matches!(next, b'1'..=b'9' | b'p' | b'P' | b'k') {
                return Err("backreferences and unicode classes are not portable");
            }
            index += 2;
            continue;
        }

        if class_depth > 0 {
            if current == b'[' {
                return Err("nested character classes are not portable");
            }
            if current == b']' {
                class_depth -= 1;
            }
            index += 1;
            continue;
        }

        match current {
            b'[' => class_depth += 1,
            b']' => return Err("unmatched character class close"),
            b'(' => {
                if matches!(bytes.get(index + 1), Some(b'?')) {
                    return Err("lookaround, named captures, inline flags, and non-capturing groups are not portable in v1");
                }
                group_depth += 1;
            }
            b')' => {
                if group_depth == 0 {
                    return Err("unmatched group close");
                }
                group_depth -= 1;
            }
            _ => {}
        }

        index += 1;
    }

    if class_depth != 0 {
        return Err("unclosed character class");
    }

    if group_depth != 0 {
        return Err("unclosed group");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::{
        permissions::PermissionsConfig, Resource, ResourceEntry, ResourceLifecycle,
        StackInputEnvironmentMapping, StackInputEnvironmentVariableType, Worker, WorkerCode,
    };
    use indexmap::IndexMap;

    fn test_stack(inputs: Vec<StackInputDefinition>) -> Stack {
        let worker = Worker::new("api".to_string())
            .code(WorkerCode::Image {
                image: "example.com/api:latest".to_string(),
            })
            .permissions("execution".to_string())
            .build();

        let mut resources = IndexMap::new();
        resources.insert(
            "api".to_string(),
            ResourceEntry {
                config: Resource::new(worker),
                lifecycle: ResourceLifecycle::Live,
                dependencies: vec![],
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        Stack {
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
            id: "test-stack".to_string(),
            resources,
            permissions: PermissionsConfig::default(),
            supported_platforms: None,
            inputs,
        }
    }

    fn string_input(id: &str) -> StackInputDefinition {
        StackInputDefinition {
            id: id.to_string(),
            kind: StackInputKind::String,
            when: None,
            provided_by: vec![StackInputProvider::Deployer],
            required: true,
            label: "Tenant slug".to_string(),
            description: "Lowercase tenant identifier.".to_string(),
            placeholder: None,
            default: None,
            platforms: None,
            validation: Some(StackInputValidation {
                min_length: Some(3),
                max_length: Some(64),
                pattern: Some("[a-z0-9][a-z0-9-]{2,62}".to_string()),
                format: None,
                min: None,
                max: None,
                values: None,
                min_items: None,
                max_items: None,
            }),
            generate: None,
            env: vec![StackInputEnvironmentMapping {
                name: "TENANT_SLUG".to_string(),
                target_resources: Some(vec!["api".to_string()]),
                var_type: Some(StackInputEnvironmentVariableType::Plain),
            }],
        }
    }

    #[tokio::test]
    async fn validates_conditional_input_references() {
        let toggle = StackInputDefinition::deployer_boolean(
            "enabled",
            "Enabled",
            "Enable snapshots",
            Some(true),
        );
        for (reference, kind, conditional, valid) in [
            ("enabled", StackInputKind::Boolean, false, true),
            ("missing", StackInputKind::Boolean, false, false),
            ("bucket", StackInputKind::Boolean, false, false),
            ("enabled", StackInputKind::String, false, false),
            ("enabled", StackInputKind::Boolean, true, false),
        ] {
            let mut toggle = toggle.clone();
            toggle.kind = kind;
            toggle.default = None;
            if conditional {
                toggle.when = Some(alien_core::StackInputCondition {
                    input: "bucket".into(),
                    equals: true,
                });
            }
            let mut bucket = string_input("bucket");
            bucket.when = Some(alien_core::StackInputCondition {
                input: reference.into(),
                equals: true,
            });
            let result = StackInputsDefinitionCheck
                .check(&test_stack(vec![toggle, bucket]), Platform::Aws)
                .await
                .unwrap();
            assert_eq!(
                result.success, valid,
                "reference {reference}: {:?}",
                result.errors
            );
            if !valid {
                assert!(
                    result.errors.iter().any(|error| error.contains("when")),
                    "{:?}",
                    result.errors
                );
            }
        }
    }

    #[tokio::test]
    async fn accepts_valid_stack_input() {
        let check = StackInputsDefinitionCheck;
        let result = check
            .check(&test_stack(vec![string_input("tenantSlug")]), Platform::Aws)
            .await
            .expect("check should run");

        assert!(result.success, "errors: {:?}", result.errors);
    }

    #[tokio::test]
    async fn rejects_non_portable_pattern() {
        let mut input = string_input("tenantSlug");
        input.validation.as_mut().unwrap().pattern = Some("(?=abc).*".to_string());

        let check = StackInputsDefinitionCheck;
        let result = check
            .check(&test_stack(vec![input]), Platform::Aws)
            .await
            .expect("check should run");

        assert!(!result.success);
        assert!(result
            .errors
            .iter()
            .any(|error| error.contains("not portable")));
    }

    #[tokio::test]
    async fn rejects_deployer_secrets_that_share_a_vault_slot() {
        let secret = |id: &str| StackInputDefinition {
            kind: StackInputKind::Secret,
            validation: None,
            ..string_input(id)
        };

        let check = StackInputsDefinitionCheck;
        let result = check
            .check(
                &test_stack(vec![secret("apiKey"), secret("api_key")]),
                Platform::Aws,
            )
            .await
            .expect("check should run");
        assert!(!result.success);
        assert!(
            result
                .errors
                .iter()
                .any(|error| error.contains("both use the deployer-secrets vault key 'api-key'")),
            "{:?}",
            result.errors
        );

        let result = check
            .check(
                &test_stack(vec![secret("apiKey"), secret("apiToken")]),
                Platform::Aws,
            )
            .await
            .expect("check should run");
        assert!(result.success, "errors: {:?}", result.errors);
    }

    #[tokio::test]
    async fn rejects_unknown_target_resource() {
        let mut input = string_input("tenantSlug");
        input.env[0].target_resources = Some(vec!["missing".to_string()]);

        let check = StackInputsDefinitionCheck;
        let result = check
            .check(&test_stack(vec![input]), Platform::Aws)
            .await
            .expect("check should run");

        assert!(!result.success);
        assert!(result
            .errors
            .iter()
            .any(|error| error.contains("targets unknown resource")));
    }

    fn conflict_stack(inputs: Vec<StackInputDefinition>) -> Stack {
        let worker = |id: &str| {
            Worker::new(id.to_string())
                .code(WorkerCode::Image {
                    image: "example/worker:latest".to_string(),
                })
                .permissions("execution".to_string())
                .build()
        };
        Stack::new("test-stack".to_string())
            .inputs(inputs)
            .add(worker("api"), ResourceLifecycle::Live)
            .add(worker("jobs"), ResourceLifecycle::Live)
            .build()
    }

    fn keyed(id: &str, kind: StackInputKind, targets: Option<&[&str]>) -> StackInputDefinition {
        let mut input = string_input(id);
        input.kind = kind;
        input.required = true;
        input.default = None;
        input.env[0].name = "API_KEY".to_string();
        input.env[0].var_type = None;
        input.env[0].target_resources =
            targets.map(|targets| targets.iter().map(|t| t.to_string()).collect());
        input
    }

    #[tokio::test]
    async fn one_variable_from_two_inputs_needs_separate_workloads() {
        let check = |inputs: Vec<StackInputDefinition>, platform| async move {
            let stack = conflict_stack(inputs);
            StackInputEnvironmentConflictsCheck
                .check(&stack, platform)
                .await
                .unwrap()
        };
        let plain = |id: &str, targets| keyed(id, StackInputKind::String, targets);
        let secret = |id: &str, targets| keyed(id, StackInputKind::Secret, targets);
        let api = Some(&["api"][..]);
        let jobs = Some(&["jobs"][..]);

        let apart = check(vec![plain("one", api), plain("two", jobs)], Platform::Aws).await;
        assert!(apart.success && apart.warnings.is_empty());

        let shared = check(
            vec![plain("one", api), plain("two", Some(&["ap*"]))],
            Platform::Aws,
        )
        .await;
        assert_eq!(
            shared.errors,
            ["Environment variable 'API_KEY' is set by both stack input 'one' and stack input 'two' on workload 'api'. Use two variable names, or separate their targets if they overlap"]
        );

        // Cloud Workers read secrets from one vault by variable name.
        let developer = |id: &str, targets| {
            let mut input = secret(id, targets);
            input.provided_by = vec![StackInputProvider::Developer];
            input
        };
        let vault = vec![developer("one", api), developer("two", jobs)];
        let aws = check(vault.clone(), Platform::Aws).await;
        assert_eq!(
            aws.errors,
            ["Environment variable 'API_KEY' is set by both stack input 'one' and stack input 'two' on Workers 'api' and 'jobs', which read secrets from one shared vault. Use two variable names, or separate their targets if they overlap"]
        );
        assert!(check(vault, Platform::Kubernetes).await.success);

        let deployer = check(vec![secret("one", api), secret("two", jobs)], Platform::Aws).await;
        assert!(deployer.success && deployer.warnings.is_empty());
        let shared = check(vec![secret("one", api), secret("two", api)], Platform::Aws).await;
        assert_eq!(shared.errors.len(), 1);

        let either = |id: &str, targets| {
            let mut input = secret(id, targets);
            input.provided_by = vec![StackInputProvider::Developer, StackInputProvider::Deployer];
            input
        };
        let either = check(vec![either("one", api), either("two", jobs)], Platform::Aws).await;
        assert!(either.success);
        assert_eq!(either.warnings.len(), 1);

        let mut twice = developer("one", api);
        let mut second = twice.env[0].clone();
        second.target_resources = Some(vec!["jobs".to_string()]);
        twice.env.push(second);
        assert!(check(vec![twice], Platform::Aws).await.success);
    }

    #[tokio::test]
    async fn inputs_a_deployment_never_answers_together_do_not_conflict() {
        let conditional = |id: &str, equals| {
            let mut input = keyed(id, StackInputKind::String, None);
            input.when = Some(alien_core::StackInputCondition {
                input: "hosted".to_string(),
                equals,
            });
            input
        };
        let errors = |inputs: Vec<StackInputDefinition>| async move {
            StackInputEnvironmentConflictsCheck
                .check(&conflict_stack(inputs), Platform::Aws)
                .await
                .unwrap()
        };
        let exclusive = errors(vec![conditional("one", true), conditional("two", false)]).await;
        assert!(exclusive.success && exclusive.warnings.is_empty());
        let together = errors(vec![conditional("one", true), conditional("two", true)]).await;
        assert!(!together.success);

        let mut on_gcp = keyed("two", StackInputKind::String, None);
        on_gcp.platforms = Some(vec![Platform::Gcp]);
        let apart = errors(vec![keyed("one", StackInputKind::String, None), on_gcp]).await;
        assert!(apart.success && apart.warnings.is_empty());

        let mut optional = keyed("two", StackInputKind::String, None);
        optional.required = false;
        let alternative = errors(vec![keyed("one", StackInputKind::String, None), optional]).await;
        assert!(alternative.success, "{:?}", alternative.errors);
        assert_eq!(alternative.warnings.len(), 1);
    }

    /// The check runs when a stack is built or released, and never on a stack that was
    /// already released.
    #[tokio::test]
    async fn an_already_released_stack_with_a_conflict_still_deploys() {
        let stack = conflict_stack(vec![
            keyed("one", StackInputKind::String, None),
            keyed("two", StackInputKind::String, None),
        ]);
        let registry = crate::PreflightRegistry::with_built_ins();
        let description = StackInputEnvironmentConflictsCheck.description();
        let named = |checks: Vec<&dyn CompileTimeCheck>| {
            checks
                .iter()
                .any(|check| check.description() == description)
        };
        assert!(named(registry.get_build_time_checks(&stack, Platform::Aws)));
        assert!(!named(
            registry.get_compile_time_checks(&stack, Platform::Aws)
        ));
    }

    fn generated_secret(length: u32) -> StackInputDefinition {
        StackInputDefinition {
            id: "databasePassword".to_string(),
            kind: StackInputKind::Secret,
            when: None,
            provided_by: vec![StackInputProvider::Developer],
            required: true,
            label: "Database password".to_string(),
            description: "Password the app uses for its database.".to_string(),
            placeholder: None,
            default: None,
            platforms: None,
            validation: None,
            generate: Some(StackInputGenerate { length }),
            env: vec![],
        }
    }

    async fn errors_for(input: StackInputDefinition) -> Vec<String> {
        StackInputsDefinitionCheck
            .check(&test_stack(vec![input]), Platform::Aws)
            .await
            .expect("check should run")
            .errors
    }

    #[tokio::test]
    async fn rejects_empty_platform_scope() {
        let mut input = generated_secret(64);
        input.platforms = Some(vec![]);
        assert!(errors_for(input.clone()).await.is_empty());
        let result = StackInputPlatformsCheck
            .check(&test_stack(vec![input]), Platform::Aws)
            .await
            .unwrap();
        assert_eq!(result.errors, vec![
            "Stack input 'databasePassword': platforms must include at least one platform; omit platforms to allow all platforms"
        ]);
        assert!(!result.success);
    }

    #[tokio::test]
    async fn conditional_inputs_enforce_provider_and_generation_rules() {
        for (dependent_deployer, controller_deployer, generated, valid) in [
            (true, false, false, false),
            (true, true, false, true),
            (false, false, false, true),
            (false, false, true, false),
        ] {
            let provider = |deployer| {
                if deployer {
                    StackInputProvider::Deployer
                } else {
                    StackInputProvider::Developer
                }
            };
            let mut dependent = if generated {
                generated_secret(64)
            } else {
                string_input("bucket")
            };
            dependent.provided_by = vec![provider(dependent_deployer)];
            dependent.when = Some(alien_core::StackInputCondition {
                input: "enabled".into(),
                equals: true,
            });
            let mut controller = StackInputDefinition::deployer_boolean(
                "enabled",
                "Enabled",
                "Enable feature",
                Some(true),
            );
            controller.provided_by = vec![provider(controller_deployer)];
            let result = StackInputsDefinitionCheck
                .check(&test_stack(vec![dependent, controller]), Platform::Aws)
                .await
                .unwrap();
            assert_eq!(result.success, valid, "deployer dependent={dependent_deployer}, deployer controller={controller_deployer}, generated={generated}: {:?}", result.errors);
            if !valid {
                assert!(result.errors.iter().any(|error| error.contains("when")));
            }
        }
    }

    #[tokio::test]
    async fn accepts_generated_developer_secret() {
        assert_eq!(errors_for(generated_secret(64)).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn rejects_misused_generate() {
        let mut not_secret = generated_secret(64);
        not_secret.kind = StackInputKind::String;
        assert_eq!(
            errors_for(not_secret).await,
            vec!["Stack input 'databasePassword': generate is only supported on secret inputs"]
        );

        let mut deployer = generated_secret(64);
        deployer.provided_by = vec![StackInputProvider::Developer, StackInputProvider::Deployer];
        assert_eq!(
            errors_for(deployer).await,
            vec!["Stack input 'databasePassword': generated inputs must be providedBy 'developer' only; Alien supplies the value, so the deployer is never asked for it"]
        );

        assert_eq!(
            errors_for(generated_secret(8)).await,
            vec![
                "Stack input 'databasePassword': generate.length must be between 16 and 256, got 8"
            ]
        );
        assert_eq!(
            errors_for(generated_secret(257)).await,
            vec!["Stack input 'databasePassword': generate.length must be between 16 and 256, got 257"]
        );

        let mut with_pattern = generated_secret(64);
        with_pattern.validation = Some(StackInputValidation {
            min_length: Some(80),
            max_length: None,
            pattern: Some("[a-f0-9]+".to_string()),
            format: None,
            min: None,
            max: None,
            values: None,
            min_items: None,
            max_items: None,
        });
        assert_eq!(
            errors_for(with_pattern).await,
            vec![
                "Stack input 'databasePassword': generate cannot be combined with pattern or format; generated values are alphanumeric",
                "Stack input 'databasePassword': generate.length 64 is outside the input's minLength/maxLength",
            ]
        );
    }
}
