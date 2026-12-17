//! The role that reads host daemons' secrets, in both AWS setup packages.
//!
//! A daemon with host access holds no cloud identity of its own, so the machine agent reads its
//! secrets from the deployment's store with a role the secrets vault carries. Only the
//! deployment's machine roles may assume it, and it reads only the values written for host
//! daemons. A stack without such a daemon renders as before.

use super::helpers::{
    assert_terraform_valid, render_with_registry, resource_attributes, role_policy_documents,
};
use alien_cloudformation::{
    generate_cloudformation_template, CfEmitter, CfExpression, CfRegistry, CfResource,
    CloudFormationOptions, CloudFormationTarget, RegistrationMode,
};
use alien_core::{
    import::EmitContext, AwsManagementConfig, ComputeCluster, Daemon, DaemonCode, DaemonRuntime,
    DeploymentConfig, EnvironmentVariablesSnapshot, ExternalBindings, ManagementConfig, Platform,
    ResourceLifecycle, Result, Stack, StackSettings, StackState,
};
use alien_preflights::runner::PreflightRunner;
use alien_terraform::{TerraformTarget, TfEmitter, TfFragment, TfRegistry};
use serde_json::{json, Value};

/// Stands in for the extension that renders compute clusters, with the node role
/// CloudFormation references.
struct ExtensionComputeCluster;

impl CfEmitter for ExtensionComputeCluster {
    fn emit_resources(&self, ctx: &EmitContext<'_>) -> Result<Vec<CfResource>> {
        let prefix = ctx.name_for(ctx.resource_id).expect("cluster logical id");
        Ok(vec![CfResource::new(
            format!("{prefix}InstanceRole"),
            "AWS::IAM::Role".to_string(),
        )])
    }

    fn emit_import_ref(&self, _ctx: &EmitContext<'_>) -> Result<CfExpression> {
        Ok(CfExpression::object([(
            "clusterId",
            CfExpression::from("compute"),
        )]))
    }
}

impl TfEmitter for ExtensionComputeCluster {
    fn emit(&self, _ctx: &EmitContext<'_>) -> Result<TfFragment> {
        Ok(TfFragment::default())
    }

    fn emit_import_ref(&self, _ctx: &EmitContext<'_>) -> Result<hcl::Expression> {
        Ok(hcl::Expression::from(hcl::Object::from([(
            hcl::ObjectKey::from("clusterId"),
            hcl::Expression::from("compute"),
        )])))
    }
}

fn daemon_stack(runtime: Option<DaemonRuntime>) -> Stack {
    let mut daemon = Daemon::new("agent".to_string())
        .cluster("compute".to_string())
        .code(DaemonCode::Image {
            image: "example.com/agent@sha256:0000000000000000000000000000000000000000000000000000000000000000".to_string(),
        })
        .build();
    daemon.runtime = runtime;
    Stack::new("agents".to_string())
        .add(
            ComputeCluster::new("compute".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .add(daemon, ResourceLifecycle::Live)
        .build()
}

fn host_network() -> Option<DaemonRuntime> {
    Some(DaemonRuntime {
        network_mode: Some("host".to_string()),
        ..Default::default()
    })
}

/// The stack as a setup package is prepared: template preflights, then mutations for a
/// deployment that does not exist yet.
async fn prepare(stack: &Stack, settings: &StackSettings) -> Stack {
    let runner = PreflightRunner::new();
    runner
        .run_template_preflights(stack, Platform::Aws)
        .await
        .expect("template preflights pass");
    let config = DeploymentConfig::builder()
        .deployment_name(stack.id().to_string())
        .stack_settings(settings.clone())
        .management_config(ManagementConfig::Aws(AwsManagementConfig {
            managing_role_arn: String::new(),
        }))
        .environment_variables(EnvironmentVariablesSnapshot {
            variables: Vec::new(),
            hash: "empty".to_string(),
            created_at: "1970-01-01T00:00:00Z".to_string(),
        })
        .allow_frozen_changes(false)
        .external_bindings(ExternalBindings::default())
        .build();
    runner
        .apply_mutations(stack.clone(), &StackState::new(Platform::Aws), &config)
        .await
        .expect("template mutations apply")
}

fn cloudformation(source: &Stack, prepared: &Stack, settings: &StackSettings) -> Value {
    let mut registry = CfRegistry::built_in();
    registry.register(
        ComputeCluster::RESOURCE_TYPE,
        Platform::Aws,
        ExtensionComputeCluster,
    );
    let template = generate_cloudformation_template(
        prepared,
        CloudFormationOptions {
            pins: alien_core::SetupPins::compiled_in(),
            registry: &registry,
            source_stack: source,
            target: CloudFormationTarget::Aws,
            stack_settings: settings.clone(),
            setup_target: "aws".to_string(),
            setup_fingerprint: "test".to_string(),
            setup_fingerprint_version: 1,
            registration: RegistrationMode::CustomResource {
                lambda_arn: "arn:aws:lambda:us-east-1:123456789012:function:register".to_string(),
                callback_url: None,
            },
            description: None,
            management_trust: Default::default(),
        },
    )
    .expect("the CloudFormation setup template renders");
    serde_json::to_value(template).unwrap()
}

const EXPECTED_TRUST: &str = r#"jsonencode({ Version = "2012-10-17", Statement = [{ Effect = "Allow", Principal = { AWS = "arn:aws:iam::${data.aws_caller_identity.current.account_id}:root" }, Action = "sts:AssumeRole", Condition = { ArnEquals = { "aws:PrincipalArn" = ["arn:aws:iam::${data.aws_caller_identity.current.account_id}:role/${local.resource_prefix}-compute-instances", "arn:aws:iam::${data.aws_caller_identity.current.account_id}:role/${local.resource_prefix}-compute-isolation-v1"] } } }] })"#;
const EXPECTED_POLICY: &str = r#"{
  Version = "2012-10-17"
  Statement = [
    {
      Effect = "Allow"
      Action = [
        "ssm:GetParameter"
      ]
      Resource = [
        "arn:aws:ssm:${data.aws_region.current.region}:${data.aws_caller_identity.current.account_id}:parameter/${local.resource_prefix}-secrets-hz.daemon-secrets.*"
      ]
    }
  ]
}"#;

/// The Terraform module, and every file of it in one text.
fn terraform(
    prepared: &Stack,
    settings: &StackSettings,
    context: &str,
) -> (alien_terraform::ModuleFiles, String) {
    let mut registry = TfRegistry::built_in();
    registry.register(
        ComputeCluster::RESOURCE_TYPE,
        Platform::Aws,
        ExtensionComputeCluster,
    );
    let module = render_with_registry(prepared, TerraformTarget::Aws, settings.clone(), &registry)
        .expect("the Terraform setup module renders");
    assert_terraform_valid(&module, context);
    let text = module
        .iter()
        .map(|(_, body)| body.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    (module, text)
}

/// Resources of `template` of `kind`.
fn resources_of<'a>(template: &'a Value, kind: &str) -> Vec<(&'a String, &'a Value)> {
    template["Resources"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, resource)| resource["Type"] == kind)
        .collect()
}

/// The setup format the template's registration declares.
fn registration_format(template: &Value) -> u32 {
    let formats: Vec<_> = resources_of(template, "AWS::CloudFormation::CustomResource")
        .into_iter()
        .filter_map(|(_, resource)| resource["Properties"]["SetupImportFormatVersion"].as_u64())
        .collect();
    assert_eq!(formats.len(), 1, "{template:#}");
    formats[0] as u32
}

#[tokio::test]
async fn a_host_daemon_stack_gets_one_reader_role_in_both_packages() {
    let source = daemon_stack(host_network());
    let settings = StackSettings::default();
    let prepared = prepare(&source, &settings).await;

    let template = cloudformation(&source, &prepared, &settings);
    let readers: Vec<_> = resources_of(&template, "AWS::IAM::Role")
        .into_iter()
        .filter(|(id, _)| id.ends_with("DaemonSecretsRole"))
        .collect();
    assert_eq!(readers.len(), 1, "{template:#}");
    let (reader_id, reader) = readers[0];
    let properties = &reader["Properties"];
    assert_eq!(
        properties["RoleName"],
        json!({"Fn::Sub": "${AWS::StackName}-daemon-secrets-sa"})
    );
    let mut keys: Vec<_> = properties.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        ["AssumeRolePolicyDocument", "Policies", "RoleName", "Tags"],
        "{reader:#}"
    );
    // Only the deployment's own machine roles may assume it.
    assert_eq!(
        properties["AssumeRolePolicyDocument"]["Statement"],
        json!([{
            "Effect": "Allow",
            "Principal": {"AWS": {"Fn::Sub": "arn:${AWS::Partition}:iam::${AWS::AccountId}:root"}},
            "Action": "sts:AssumeRole",
            "Condition": {"ArnEquals": {"aws:PrincipalArn": [
                {"Fn::GetAtt": ["ComputeInstanceRole", "Arn"]},
                {"Fn::Sub": "arn:${AWS::Partition}:iam::${AWS::AccountId}:role/${AWS::StackName}-compute-isolation-v1"},
            ]}},
        }]),
        "{reader:#}"
    );
    // Nothing else refers to it, by id or by name, except the vault's registration, which
    // reports its ARN. So no other policy can be attached to it.
    let mut arn_readers = 0;
    for (id, resource) in template["Resources"].as_object().unwrap() {
        if id == reader_id {
            continue;
        }
        let properties = resource["Properties"].to_string();
        for reference in [
            format!(r#"{{"Ref":"{reader_id}"}}"#),
            format!("${{{reader_id}}}"),
            format!("${{{reader_id}."),
            "daemon-secrets-sa".to_string(),
        ] {
            assert!(
                !properties.contains(&reference),
                "{id} refers to {reference}: {resource:#}"
            );
        }
        arn_readers += properties
            .matches(&format!(r#"{{"Fn::GetAtt":["{reader_id}","Arn"]}}"#))
            .count();
        assert_eq!(
            properties
                .matches(&format!(r#""Fn::GetAtt":["{reader_id}""#))
                .count(),
            properties
                .matches(&format!(r#"{{"Fn::GetAtt":["{reader_id}","Arn"]}}"#))
                .count(),
            "{id}: {resource:#}"
        );
    }
    assert_eq!(arn_readers, 1, "{template:#}");
    // It reads only the values written for host daemons in this deployment's vault.
    let policies = properties["Policies"].as_array().unwrap();
    assert_eq!(policies.len(), 1, "{policies:?}");
    assert_eq!(
        policies[0]["PolicyDocument"]["Statement"],
        json!([{
            "Effect": "Allow",
            "Action": "ssm:GetParameter",
            "Resource": {"Fn::Sub": "arn:${AWS::Partition}:ssm:${AWS::Region}:${AWS::AccountId}:parameter/${AWS::StackName}-secrets-hz.daemon-secrets.*"},
        }])
    );
    let registration = template.to_string();
    assert!(
        registration.contains(&format!(
            r#""daemonSecretsRoleArn":{{"Fn::GetAtt":["{reader_id}","Arn"]}}"#
        )),
        "{registration}"
    );
    assert_eq!(registration_format(&template), 4);

    let (files, module) = terraform(&prepared, &settings, "host daemon reader");
    let roles: Vec<_> = resource_attributes(&files, "aws_iam_role")
        .into_iter()
        .filter(|(label, _)| label == "secrets_daemon_secrets")
        .collect();
    assert_eq!(roles.len(), 1, "{module}");
    let role = &roles[0].1;
    assert_eq!(
        role.keys().map(String::as_str).collect::<Vec<_>>(),
        ["assume_role_policy", "depends_on", "name", "tags"],
        "{module}"
    );
    assert!(role["name"].contains(r#""daemon-secrets-sa""#), "{module}");
    // Only the deployment's own machine roles may assume it.
    assert_eq!(role["assume_role_policy"], EXPECTED_TRUST, "{module}");
    // It reads only the values written for host daemons in this deployment's vault. The
    // documents cover the module's own policies; a managed policy attached by its ARN would
    // be missing from them, so none is.
    let policies = role_policy_documents(&files, "secrets_daemon_secrets");
    assert_eq!(policies.len(), 1, "{module}");
    assert_eq!(policies[0].1.to_string(), EXPECTED_POLICY, "{module}");
    assert!(
        resource_attributes(&files, "aws_iam_role_policy_attachment")
            .iter()
            .filter(|(_, attachment)| attachment["role"].contains("secrets_daemon_secrets"))
            .all(|(_, attachment)| attachment["policy_arn"].starts_with("aws_iam_policy.")),
        "{module}"
    );
    assert!(
        module.contains("daemonSecretsRoleArn = aws_iam_role.secrets_daemon_secrets.arn"),
        "{module}"
    );
}

/// Only a daemon with host access needs the role. Without one, neither package has it, nor a
/// secrets vault, and both keep their setup format.
#[tokio::test]
async fn a_stack_without_a_host_daemon_renders_as_before() {
    let source = daemon_stack(None);
    let settings = StackSettings::default();
    let prepared = prepare(&source, &settings).await;
    assert!(!prepared
        .resources
        .contains_key(alien_core::SECRETS_VAULT_ID));
    let template = cloudformation(&source, &prepared, &settings);
    assert!(!template.to_string().contains("daemon-secrets"));
    assert_eq!(
        registration_format(&template),
        alien_core::import::CURRENT_SETUP_IMPORT_FORMAT_VERSION
    );
    let (_, module) = terraform(&prepared, &settings, "isolated daemon");
    assert!(!module.contains("daemon-secrets"), "{module}");
}

/// Every `Fn::GetAtt` and `Ref` in `value` that names something `template` does not declare.
/// CloudFormation refuses such a template before it creates anything.
fn undeclared_references(template: &Value, value: &Value, missing: &mut Vec<String>) {
    let declared = |name: &str| {
        name.starts_with("AWS::")
            || template["Resources"].get(name).is_some()
            || template["Parameters"].get(name).is_some()
    };
    match value {
        Value::Object(object) => {
            for (key, inner) in object {
                let target = match (key.as_str(), inner) {
                    ("Fn::GetAtt", Value::Array(parts)) => parts.first().and_then(Value::as_str),
                    ("Fn::GetAtt", Value::String(path)) => path.split('.').next(),
                    ("Ref", Value::String(name)) => Some(name.as_str()),
                    _ => None,
                };
                if let Some(target) = target.filter(|target| !declared(target)) {
                    missing.push(format!("{key} {target}"));
                }
                undeclared_references(template, inner, missing);
            }
        }
        Value::Array(items) => {
            for item in items {
                undeclared_references(template, item, missing);
            }
        }
        _ => {}
    }
}

/// An automatic package leaves the compute cluster to the runtime, so the package declares no
/// node role to point at. The reader trusts the node roles the runtime creates, by name, and
/// no `Ref` or `Fn::GetAtt` in the CloudFormation template names something it does not declare.
#[tokio::test]
async fn an_automatic_package_trusts_the_node_roles_the_runtime_creates() {
    let source = daemon_stack(host_network());
    let settings = StackSettings {
        setup_management: alien_core::SetupManagement::Automatic,
        ..StackSettings::default()
    };
    let prepared = prepare(&source, &settings).await;

    let template = cloudformation(&source, &prepared, &settings);
    let mut missing = Vec::new();
    undeclared_references(&template, &template, &mut missing);
    assert_eq!(missing, Vec::<String>::new(), "{template:#}");
    let readers: Vec<_> = resources_of(&template, "AWS::IAM::Role")
        .into_iter()
        .filter(|(id, _)| id.ends_with("DaemonSecretsRole"))
        .collect();
    assert_eq!(readers.len(), 1, "{template:#}");
    assert_eq!(
        readers[0].1["Properties"]["AssumeRolePolicyDocument"]["Statement"][0]["Condition"],
        json!({"ArnEquals": {"aws:PrincipalArn": [
            {"Fn::Sub": "arn:${AWS::Partition}:iam::${AWS::AccountId}:role/${AWS::StackName}-compute-role"},
            {"Fn::Sub": "arn:${AWS::Partition}:iam::${AWS::AccountId}:role/${AWS::StackName}-compute-isolation-v1-role"},
        ]}}),
        "{template:#}"
    );

    let (files, module) = terraform(&prepared, &settings, "automatic host daemon reader");
    let roles: Vec<_> = resource_attributes(&files, "aws_iam_role")
        .into_iter()
        .filter(|(label, _)| label == "secrets_daemon_secrets")
        .collect();
    assert_eq!(roles.len(), 1, "{module}");
    assert_eq!(
        roles[0].1["assume_role_policy"],
        EXPECTED_TRUST
            .replace("-compute-instances", "-compute-role")
            .replace("-compute-isolation-v1\"", "-compute-isolation-v1-role\""),
        "{module}"
    );
}
