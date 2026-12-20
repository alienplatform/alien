//! Shared helpers used across AWS CloudFormation emitters.
//!
//! Anything that touches more than one resource (intrinsic-function helpers,
//! tag block, JSON-to-CFN conversion, network expression helpers, IAM
//! trust-policy boilerplate) lives here so the per-resource emitters stay
//! focused on what they emit, not how they emit it.

use crate::template::{CfExpression, CfResource};
use alien_core::{
    import::EmitContext, ownership_policy_for_resource_type, ErrorData, Network, NetworkSettings,
    PermissionProfile, PermissionSetReference, RemoteStackManagement, ResourceDefinition,
    ResourceRef, ResourceType, Result, ServiceAccount, Storage, Worker, ALIEN_MANAGED_BY_TAG_KEY,
    ALIEN_RESOURCE_TAG_KEY, ALIEN_STACK_TAG_KEY,
};
use alien_error::{AlienError, Context, IntoAlienError};
use indexmap::IndexMap;
use serde_json::Value as JsonValue;
use std::collections::{BTreeSet, HashSet};

pub const PARAM_MANAGING_ROLE_ARN: &str = "ManagingRoleArn";
/// The control plane's ExternalId for this customer. The management and
/// remote-bindings roles require it as `sts:ExternalId` when it is set.
pub const PARAM_MANAGEMENT_EXTERNAL_ID: &str = "ManagementExternalId";
/// True when `ManagementExternalId` is not empty.
pub const CONDITION_HAS_MANAGEMENT_EXTERNAL_ID: &str = "HasManagementExternalId";
pub const PARAM_MANAGING_ACCOUNT_ID: &str = "ManagingAccountId";
pub const PARAM_VPC_CIDR: &str = "VpcCidr";
pub const PARAM_PUBLIC_SUBNET_IDS: &str = "PublicSubnetIds";
pub const PARAM_PRIVATE_SUBNET_IDS: &str = "PrivateSubnetIds";
pub const PARAM_SECURITY_GROUP_IDS: &str = "SecurityGroupIds";

pub const CONDITION_NETWORK_CREATE_AZ2: &str = "NetworkCreateUseAz2";
pub const CONDITION_NETWORK_CREATE_AZ3: &str = "NetworkCreateUseAz3";
const CONDITION_NETWORK_AZ2: &str = "NetworkUseAz2";
const CONDITION_NETWORK_AZ3: &str = "NetworkUseAz3";
pub const CONDITION_HAS_VPC_CIDR: &str = "HasVpcCidr";
pub const CONDITION_NETWORK_MODE_CREATE: &str = "NetworkModeCreate";
const CONDITION_NETWORK_MODE_USE_EXISTING: &str = "NetworkModeUseExisting";
/// True when setup has explicit subnet IDs, either created by the package or supplied by the user.
pub(crate) const CONDITION_NETWORK_MODE_HAS_NAMED_SUBNETS: &str = "NetworkModeHasNamedSubnets";

pub const INLINE_POLICY_NAME: &str = "deployment-permissions";
const MAX_MANAGED_POLICY_BYTES: usize = 5_500;
// Use the supported deployment prefix ceiling, not the shorter template token.
const MAX_POLICY_STACK_NAME_LEN: usize = 40;
const MAX_POLICY_REGION_LEN: usize = 16;

/// Merges statements that differ only in their actions (see [`merge_statement_actions`]), then
/// packs them into as few documents below AWS's managed-policy size limit as fit, first-fit
/// decreasing: largest statement first (ties keep their order), each into the first
/// document it fits. A greedy split in the original order leaves room unused in most documents,
/// which can push a role over the per-role quota of attached policies. Each document lists its
/// statements in their original order, and the same statements always give the same documents.
pub(crate) fn chunk_managed_policy_statements(
    statements: Vec<CfExpression>,
) -> Result<Vec<CfExpression>> {
    let statements = merge_statement_actions(statements)?;
    let mut sized = Vec::with_capacity(statements.len());
    for (index, statement) in statements.into_iter().enumerate() {
        let size = managed_policy_document_size(std::slice::from_ref(&statement))?;
        if size > MAX_MANAGED_POLICY_BYTES {
            return Err(AlienError::new(ErrorData::GenericError {
                message: "AWS IAM statement is too large for a managed policy".to_string(),
            }));
        }
        sized.push((size, index, statement));
    }
    sized.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));

    let mut chunks: Vec<Vec<(usize, CfExpression)>> = Vec::new();
    for (_, index, statement) in sized {
        let mut placed = false;
        for chunk in chunks.iter_mut() {
            let mut candidate: Vec<CfExpression> = chunk
                .iter()
                .map(|(_, statement)| statement.clone())
                .collect();
            candidate.push(statement.clone());
            if managed_policy_document_size(&candidate)? <= MAX_MANAGED_POLICY_BYTES {
                chunk.push((index, statement.clone()));
                placed = true;
                break;
            }
        }
        if !placed {
            chunks.push(vec![(index, statement)]);
        }
    }
    Ok(chunks
        .into_iter()
        .map(|mut chunk| {
            chunk.sort_by_key(|(index, _)| *index);
            managed_policy_document(chunk.into_iter().map(|(_, statement)| statement).collect())
        })
        .collect())
}

/// Sid of the statement that refuses the management role writes under `/signed/`. It was added
/// after installs existed, so it is placed after packing (see [`append_statements`]) and the
/// statements an install already has stay in the documents they are in.
pub(crate) const SIGNING_SETTINGS_DENY_SID: &str = "OnlySetupChangesSigningSettings";

/// Splits out the statements named `sid`: (the others, the named ones), in order.
pub(crate) fn take_statements_with_sid(
    statements: Vec<CfExpression>,
    sid: &str,
) -> (Vec<CfExpression>, Vec<CfExpression>) {
    statements.into_iter().partition(|statement| {
        !matches!(statement, CfExpression::Object(object)
            if object.get("Sid") == Some(&CfExpression::from(sid)))
    })
}

/// Adds `statements` after the packed `documents` without moving anything in them: onto the
/// last document while it stays below the size limit, otherwise as a document of their own.
pub(crate) fn append_statements(
    mut documents: Vec<CfExpression>,
    statements: Vec<CfExpression>,
) -> Result<Vec<CfExpression>> {
    if statements.is_empty() {
        return Ok(documents);
    }
    let existing = match documents.last() {
        Some(CfExpression::Object(document)) => match document.get("Statement") {
            Some(CfExpression::List(existing)) => existing.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let mut combined = existing;
    combined.extend(statements.iter().cloned());
    if !documents.is_empty() && managed_policy_document_size(&combined)? <= MAX_MANAGED_POLICY_BYTES
    {
        *documents.last_mut().expect("not empty") = managed_policy_document(combined);
    } else {
        documents.push(managed_policy_document(statements));
    }
    Ok(documents)
}

/// Merges statements that differ only in their actions: same effect, same resources and same
/// conditions. A statement allows or denies each of its actions on each resource under its
/// conditions independently, so one statement with the union of the actions means exactly what
/// the separate statements meant, and the shared resources and conditions are written once.
/// The merged statement keeps the first statement's Sid and position, and is never larger than
/// a policy holds. Statements with `NotAction` or `NotResource`, or with actions that are not
/// plain strings (such as an intrinsic function), stay as they are.
fn merge_statement_actions(statements: Vec<CfExpression>) -> Result<Vec<CfExpression>> {
    fn scope(statement: &IndexMap<String, CfExpression>) -> Option<IndexMap<&str, &CfExpression>> {
        let plain_actions = match statement.get("Action")? {
            CfExpression::String(_) => true,
            CfExpression::List(values) => values
                .iter()
                .all(|value| matches!(value, CfExpression::String(_))),
            _ => false,
        };
        if !plain_actions
            || statement.contains_key("NotAction")
            || statement.contains_key("NotResource")
        {
            return None;
        }
        Some(
            statement
                .iter()
                .filter(|(key, _)| !matches!(key.as_str(), "Sid" | "Action"))
                .map(|(key, value)| (key.as_str(), value))
                .collect(),
        )
    }
    fn actions(value: &CfExpression) -> Vec<CfExpression> {
        match value {
            CfExpression::List(values) => values.clone(),
            value => vec![value.clone()],
        }
    }

    let mut merged: Vec<CfExpression> = Vec::with_capacity(statements.len());
    for statement in statements {
        let CfExpression::Object(object) = &statement else {
            merged.push(statement);
            continue;
        };
        let Some(statement_scope) = scope(object) else {
            merged.push(statement);
            continue;
        };
        let mut placed = false;
        for existing in merged.iter_mut() {
            let CfExpression::Object(existing) = existing else {
                continue;
            };
            if scope(existing).as_ref() != Some(&statement_scope) {
                continue;
            }
            let mut combined = actions(&existing["Action"]);
            for action in actions(&object["Action"]) {
                if !combined.contains(&action) {
                    combined.push(action);
                }
            }
            let mut candidate = existing.clone();
            candidate.insert("Action".to_string(), CfExpression::list(combined));
            // A merge never makes a statement too large for a policy of its own.
            if managed_policy_document_size(&[CfExpression::Object(candidate.clone())])?
                <= MAX_MANAGED_POLICY_BYTES
            {
                *existing = candidate;
                placed = true;
                break;
            }
        }
        if !placed {
            merged.push(statement);
        }
    }
    Ok(merged)
}

fn managed_policy_document(statements: Vec<CfExpression>) -> CfExpression {
    CfExpression::object([
        ("Version", CfExpression::from("2012-10-17")),
        ("Statement", CfExpression::list(statements)),
    ])
}

fn managed_policy_document_size(statements: &[CfExpression]) -> Result<usize> {
    serde_json::to_string(&managed_policy_document(statements.to_vec()))
        .into_alien_error()
        .context(ErrorData::TemplateSerializationFailed {
            format: "CloudFormation IAM policy".to_string(),
            reason: "Failed to serialize IAM policy for size validation".to_string(),
        })
        .map(|policy| {
            // Keep intrinsic syntax overhead as headroom, but never let its short
            // placeholders hide growth when CloudFormation substitutes real values.
            // Other dynamic references still need validation with resolved inputs.
            let expansion = [
                ("${AWS::StackName}", MAX_POLICY_STACK_NAME_LEN),
                ("${AWS::Region}", MAX_POLICY_REGION_LEN),
            ]
            .into_iter()
            .map(|(token, length)| {
                policy.matches(token).count() * length.saturating_sub(token.len())
            })
            .sum::<usize>();
            policy.len() + expansion
        })
}

/// Downcast `ctx.resource.config` to the typed resource definition or return
/// a typed `UnexpectedResourceType` error.
pub fn resource_config<'a, T>(ctx: &'a EmitContext<'_>, expected: ResourceType) -> Result<&'a T>
where
    T: ResourceDefinition,
{
    ctx.resource.config.downcast_ref::<T>().ok_or_else(|| {
        AlienError::new(ErrorData::UnexpectedResourceType {
            resource_id: ctx.resource_id.to_string(),
            expected,
            actual: ctx.resource.config.resource_type(),
        })
    })
}

/// Look up the precomputed CloudFormation logical id for the current
/// emitter context.
pub fn required_logical_id<'a>(ctx: &'a EmitContext<'_>) -> Result<&'a str> {
    ctx.name_for(ctx.resource_id).ok_or_else(|| {
        AlienError::new(ErrorData::GenericError {
            message: format!(
                "missing CloudFormation logical id for resource '{}'",
                ctx.resource_id
            ),
        })
    })
}

/// Look up the precomputed logical id for a referenced resource.
pub fn logical_id_for_ref<'a>(
    ctx: &'a EmitContext<'_>,
    reference: &ResourceRef,
) -> Result<&'a str> {
    ctx.name_for(reference.id()).ok_or_else(|| {
        AlienError::new(ErrorData::GenericError {
            message: format!(
                "missing CloudFormation logical id for referenced resource '{}'",
                reference.id()
            ),
        })
    })
}

/// `${AWS::StackName}-{suffix}` template expression.
pub fn stack_name(suffix: &str) -> CfExpression {
    CfExpression::sub(format!("${{AWS::StackName}}-{suffix}"))
}

/// First segment of the stack id GUID (8 hex chars). Appended to physical
/// resource names that must be globally or account unique (S3 buckets,
/// OpenSearch Serverless collections).
pub fn stack_id_short_suffix() -> CfExpression {
    CfExpression::object([(
        "Fn::Select",
        CfExpression::list([
            CfExpression::Integer(0),
            CfExpression::object([(
                "Fn::Split",
                CfExpression::list([
                    CfExpression::from("-"),
                    CfExpression::object([(
                        "Fn::Select",
                        CfExpression::list([
                            CfExpression::Integer(2),
                            CfExpression::object([(
                                "Fn::Split",
                                CfExpression::list([
                                    CfExpression::from("/"),
                                    CfExpression::ref_("AWS::StackId"),
                                ]),
                            )]),
                        ]),
                    )]),
                ]),
            )]),
        ]),
    )])
}

/// Standard resource tags.
pub fn tags(ctx: &EmitContext<'_>) -> CfExpression {
    CfExpression::list([
        tag(ALIEN_MANAGED_BY_TAG_KEY, "setup"),
        tag_expr(ALIEN_STACK_TAG_KEY, CfExpression::ref_("AWS::StackName")),
        tag(ALIEN_RESOURCE_TAG_KEY, ctx.resource_id),
        tag_expr(
            "resource-type",
            CfExpression::from(resource_type_tag_value(ctx)),
        ),
    ])
}

fn resource_type_tag_value(ctx: &EmitContext<'_>) -> String {
    if ctx.resource.config.resource_type() == RemoteStackManagement::RESOURCE_TYPE {
        "management".to_string()
    } else {
        ctx.resource.config.resource_type().to_string()
    }
}

pub fn tag(key: &str, value: &str) -> CfExpression {
    tag_expr(key, CfExpression::from(value))
}

pub fn tag_expr(key: &str, value: CfExpression) -> CfExpression {
    CfExpression::object([("Key", CfExpression::from(key)), ("Value", value)])
}

/// The `Condition` of a trust statement that lets the managing role assume a
/// setup-created role.
///
/// With `ManagementExternalId` set, the caller must also send it as
/// `sts:ExternalId`, so the managing role, which many customers trust, cannot
/// be pointed at this customer's role on behalf of someone else. With it
/// empty the condition resolves to exactly the trust stacks had before the
/// parameter existed, so updating an old stack without a value changes nothing.
pub fn managing_role_trust_condition() -> CfExpression {
    let principal = || {
        (
            "aws:PrincipalArn",
            CfExpression::ref_(PARAM_MANAGING_ROLE_ARN),
        )
    };
    CfExpression::object([(
        "StringEquals",
        CfExpression::if_(
            CONDITION_HAS_MANAGEMENT_EXTERNAL_ID,
            CfExpression::object([
                principal(),
                (
                    "sts:ExternalId",
                    CfExpression::ref_(PARAM_MANAGEMENT_EXTERNAL_ID),
                ),
            ]),
            CfExpression::object([principal()]),
        ),
    )])
}

/// The trust statement that lets the managing role assume a setup-created role.
pub fn managing_role_trust_statement() -> CfExpression {
    CfExpression::object([
        ("Sid", CfExpression::from("AllowManagingRole")),
        ("Effect", CfExpression::from("Allow")),
        (
            "Principal",
            CfExpression::object([("AWS", CfExpression::ref_(PARAM_MANAGING_ROLE_ARN))]),
        ),
        ("Action", CfExpression::from("sts:AssumeRole")),
        ("Condition", managing_role_trust_condition()),
    ])
}

/// `aws:PrincipalArn` plus `Service` trust policy block.
pub fn service_trust_policy<I, S>(services: I) -> CfExpression
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let services: Vec<CfExpression> = services
        .into_iter()
        .map(|service| CfExpression::from(service.into()))
        .collect();
    let principal = if services.len() == 1 {
        services.first().cloned().expect("len checked")
    } else {
        CfExpression::list(services)
    };

    CfExpression::object([
        ("Version", CfExpression::from("2012-10-17")),
        (
            "Statement",
            CfExpression::list([CfExpression::object([
                ("Effect", CfExpression::from("Allow")),
                ("Principal", CfExpression::object([("Service", principal)])),
                ("Action", CfExpression::from("sts:AssumeRole")),
            ])]),
        ),
    ])
}

/// Gives every statement of one policy document a unique Sid. A statement identical to an
/// earlier one is dropped first: two permission sets in one role can grant the same thing
/// (`worker/management` and `worker/heartbeat` both list event source mappings).
pub fn uniquify_iam_statement_sids(statements: Vec<CfExpression>) -> Vec<CfExpression> {
    let mut used_sids = BTreeSet::new();
    let mut unique: Vec<CfExpression> = Vec::with_capacity(statements.len());
    for statement in statements {
        if !unique.contains(&statement) {
            unique.push(statement);
        }
    }

    unique
        .into_iter()
        .map(|statement| {
            let CfExpression::Object(mut statement_object) = statement else {
                return statement;
            };
            let Some(CfExpression::String(sid)) = statement_object.get_mut("Sid") else {
                return CfExpression::Object(statement_object);
            };

            let base_sid = sid.clone();
            if used_sids.insert(base_sid.clone()) {
                return CfExpression::Object(statement_object);
            }

            let mut suffix = 2usize;
            loop {
                let candidate = format!("{base_sid}{suffix}");
                if used_sids.insert(candidate.clone()) {
                    *sid = candidate;
                    return CfExpression::Object(statement_object);
                }
                suffix += 1;
            }
        })
        .collect()
}

/// `Fn::GetAZs` → list of availability zones for the active region.
pub fn get_azs() -> CfExpression {
    CfExpression::object([("Fn::GetAZs", CfExpression::ref_("AWS::Region"))])
}

/// `Fn::Select [n, value]`.
pub fn select(index: usize, values: CfExpression) -> CfExpression {
    CfExpression::object([(
        "Fn::Select",
        CfExpression::list([CfExpression::Integer(index as i64), values]),
    )])
}

/// List-valued parameter, with CloudFormation's blank sentinel removed.
pub fn list_parameter_value(parameter: &str) -> CfExpression {
    CfExpression::if_(
        format!("Has{parameter}"),
        CfExpression::ref_(parameter),
        CfExpression::list([]),
    )
}

/// Optional existing workload security group. Never select from an absent list.
pub fn existing_security_group_id() -> CfExpression {
    CfExpression::if_(
        "HasSecurityGroupIds",
        select(0, CfExpression::ref_(PARAM_SECURITY_GROUP_IDS)),
        CfExpression::no_value(),
    )
}

/// AZ-conditional name used by `Network::Create` subnets / route tables.
pub fn az_condition(index: usize) -> Option<&'static str> {
    match index {
        0 => None,
        1 => Some(CONDITION_NETWORK_CREATE_AZ2),
        2 => Some(CONDITION_NETWORK_CREATE_AZ3),
        _ => unreachable!("only three AZ slots are emitted"),
    }
}

/// Per-AZ subnet refs for the created VPC, with `Fn::If` masking AZ 2/3
/// when the customer requested fewer.
pub fn subnet_refs(prefix: &str, kind: &str) -> CfExpression {
    CfExpression::list([
        CfExpression::ref_(format!("{prefix}{kind}1")),
        CfExpression::if_(
            CONDITION_NETWORK_CREATE_AZ2,
            CfExpression::ref_(format!("{prefix}{kind}2")),
            CfExpression::no_value(),
        ),
        CfExpression::if_(
            CONDITION_NETWORK_CREATE_AZ3,
            CfExpression::ref_(format!("{prefix}{kind}3")),
            CfExpression::no_value(),
        ),
    ])
}

/// The same refs for the setup registration: the list for the requested zone
/// count, chosen whole (see `complete_lists_by_zone_count`).
pub fn registered_subnet_refs(prefix: &str, kind: &str) -> CfExpression {
    complete_lists_by_zone_count(
        CONDITION_NETWORK_CREATE_AZ3,
        CONDITION_NETWORK_CREATE_AZ2,
        (1..=3)
            .map(|zone| CfExpression::ref_(format!("{prefix}{kind}{zone}")))
            .collect(),
    )
}

/// Per-AZ availability-zone names for the setup registration, chosen whole by zone count.
pub fn availability_zone_names(ctx: &EmitContext<'_>) -> CfExpression {
    let eks = super::eks_availability_zones::required(ctx);
    complete_lists_by_zone_count(
        CONDITION_NETWORK_AZ3,
        CONDITION_NETWORK_AZ2,
        (0..3)
            .map(|index| {
                if eks {
                    select(index, super::eks_availability_zones::zones("ZoneNames"))
                } else {
                    super::machine_availability_zones::zone(ctx, index)
                }
            })
            .collect(),
    )
}

/// One list per zone count, chosen whole. A list that masks its 2nd and 3rd
/// elements with `Fn::If(.., AWS::NoValue)` loses them natively, but the verified
/// setup intent carries the registration as JSON text, where each masked element
/// becomes a literal `null` that the importer rejects.
fn complete_lists_by_zone_count(
    three_zones: &str,
    two_zones: &str,
    values: Vec<CfExpression>,
) -> CfExpression {
    let [first, second, third]: [CfExpression; 3] = values
        .try_into()
        .unwrap_or_else(|_| unreachable!("a network spans at most three zones"));
    // The three-zone condition only holds when the two-zone one does, and a
    // reference to the second zone's resource must sit under its own condition.
    CfExpression::if_(
        two_zones,
        CfExpression::if_(
            three_zones,
            CfExpression::list([first.clone(), second.clone(), third]),
            CfExpression::list([first.clone(), second]),
        ),
        CfExpression::list([first]),
    )
}

/// Whether the template withholds `use-default` from `NetworkMode`, so setup always names subnets:
/// a restricted sandbox's connector needs them, and so does a protected stack's verifier, which
/// launches machines only into subnets setup fixes. CloudFormation can't resolve the account
/// default VPC's subnets, so a protected stack with machines in it would deploy, then have every
/// machine launch refused.
pub(crate) fn network_mode_names_subnets(stack: &alien_core::Stack) -> bool {
    alien_core::restricts_network_mode(stack, false)
        || alien_core::verifier_launches_machines(stack)
}

/// The created resource when this stack builds the VPC, otherwise the bring-your-own parameter.
///
/// The innermost branch exists only for use-default. A stack that cannot offer that mode collapses
/// to two branches, because leaving the third in place is template logic nothing can reach.
pub(crate) fn created_or_provided(
    ctx: &EmitContext<'_>,
    created: CfExpression,
    provided: CfExpression,
) -> CfExpression {
    let otherwise = if ctx.targets_kubernetes || network_mode_names_subnets(ctx.stack) {
        provided
    } else {
        CfExpression::if_(
            CONDITION_NETWORK_MODE_USE_EXISTING,
            provided,
            CfExpression::no_value(),
        )
    };
    CfExpression::if_(CONDITION_NETWORK_MODE_CREATE, created, otherwise)
}

/// VPC ID expression: created VPC ref, existing VPC parameter, or nothing.
pub fn vpc_id_expr(ctx: &EmitContext<'_>) -> CfExpression {
    let Some((network_id, network)) = default_network(ctx) else {
        return CfExpression::ref_("VpcId");
    };
    match &network.settings {
        NetworkSettings::Create { .. } => created_or_provided(
            ctx,
            CfExpression::ref_(format!("{network_id}Vpc")),
            CfExpression::ref_("VpcId"),
        ),
        NetworkSettings::UseDefault => CfExpression::no_value(),
        NetworkSettings::ByoVpcAws { .. }
        | NetworkSettings::ByoVpcGcp { .. }
        | NetworkSettings::ByoVnetAzure { .. } => CfExpression::ref_("VpcId"),
    }
}

/// Private subnet IDs expression — uses created VPC subnets when this
/// stack creates the VPC, existing subnet parameter otherwise.
pub fn private_subnet_ids_expr(ctx: &EmitContext<'_>) -> CfExpression {
    let Some((network_id, network)) = default_network(ctx) else {
        return CfExpression::ref_(PARAM_PRIVATE_SUBNET_IDS);
    };
    match &network.settings {
        NetworkSettings::Create { .. } => created_or_provided(
            ctx,
            subnet_refs(network_id, "PrivateSubnet"),
            CfExpression::ref_(PARAM_PRIVATE_SUBNET_IDS),
        ),
        NetworkSettings::UseDefault => CfExpression::no_value(),
        NetworkSettings::ByoVpcAws { .. }
        | NetworkSettings::ByoVpcGcp { .. }
        | NetworkSettings::ByoVnetAzure { .. } => CfExpression::ref_(PARAM_PRIVATE_SUBNET_IDS),
    }
}

/// Public subnet IDs expression — uses created VPC subnets when this
/// stack creates the VPC, existing subnet parameter otherwise.
pub fn public_subnet_ids_expr(ctx: &EmitContext<'_>) -> CfExpression {
    let Some((network_id, network)) = default_network(ctx) else {
        return CfExpression::ref_(PARAM_PUBLIC_SUBNET_IDS);
    };
    match &network.settings {
        NetworkSettings::Create { .. } => created_or_provided(
            ctx,
            subnet_refs(network_id, "PublicSubnet"),
            CfExpression::ref_(PARAM_PUBLIC_SUBNET_IDS),
        ),
        NetworkSettings::UseDefault => CfExpression::no_value(),
        NetworkSettings::ByoVpcAws { .. }
        | NetworkSettings::ByoVpcGcp { .. }
        | NetworkSettings::ByoVnetAzure { .. } => CfExpression::ref_(PARAM_PUBLIC_SUBNET_IDS),
    }
}

/// Security-group IDs expression: created security group ID or existing
/// security group ID parameter.
pub fn security_group_ids_expr(ctx: &EmitContext<'_>) -> CfExpression {
    let Some((network_id, network)) = default_network(ctx) else {
        return list_parameter_value(PARAM_SECURITY_GROUP_IDS);
    };
    match &network.settings {
        NetworkSettings::Create { .. } => created_or_provided(
            ctx,
            CfExpression::list([CfExpression::get_att(
                format!("{network_id}SecurityGroup"),
                "GroupId",
            )]),
            list_parameter_value(PARAM_SECURITY_GROUP_IDS),
        ),
        NetworkSettings::UseDefault => CfExpression::no_value(),
        NetworkSettings::ByoVpcAws { .. }
        | NetworkSettings::ByoVpcGcp { .. }
        | NetworkSettings::ByoVnetAzure { .. } => list_parameter_value(PARAM_SECURITY_GROUP_IDS),
    }
}

/// First [`Network`] resource in the stack, with its logical id. Used
/// across compute emitters that need to know whether a VPC exists.
pub fn default_network<'a>(ctx: &EmitContext<'a>) -> Option<(&'a str, &'a Network)> {
    ctx.stack.resources().find_map(|(id, entry)| {
        let network = entry.config.downcast_ref::<Network>()?;
        let logical_id = ctx.name_for(id)?;
        Some((logical_id, network))
    })
}

/// Look up the IAM role logical id for a service account by permissions
/// profile (the `<profile>-sa` convention used across AWS resources).
pub fn service_account_role_id(ctx: &EmitContext<'_>, profile_name: &str) -> Option<String> {
    let service_account_id = format!("{profile_name}-sa");
    let (_id, entry) = ctx
        .stack
        .resources()
        .find(|(id, _entry)| id.as_str() == service_account_id)?;
    entry.config.downcast_ref::<ServiceAccount>()?;
    Some(format!("{}Role", ctx.name_for(&service_account_id)?))
}

/// IAM permissions for a function's link to another resource. Returns one
/// or more statement objects ready to splice into a policy document.
/// Result of [`role_for_profile_or_fallback`] — either the SA role's ARN
/// expression and no extra resources, or a fallback role's ARN expression
/// with the role resource that backs it.
#[derive(Debug)]
pub struct RoleSelection {
    pub arn: CfExpression,
    pub resource_id: Option<String>,
    pub resources: Vec<CfResource>,
}

/// If the stack has a `<profile>-sa` ServiceAccount, return its role ARN.
/// Otherwise emit a fallback service role with the given trust principal
/// and inline policy.
pub fn role_for_profile_or_fallback(
    ctx: &EmitContext<'_>,
    profile_name: &str,
    fallback_role_id: &str,
    service_principal: &str,
    fallback_policy: CfExpression,
) -> Result<RoleSelection> {
    if let Some(role_id) = service_account_role_id(ctx, profile_name) {
        return Ok(RoleSelection {
            arn: CfExpression::get_att(role_id, "Arn"),
            resource_id: None,
            resources: vec![],
        });
    }

    let role = fallback_service_role(ctx, fallback_role_id, service_principal, fallback_policy);
    Ok(RoleSelection {
        arn: CfExpression::get_att(fallback_role_id, "Arn"),
        resource_id: Some(fallback_role_id.to_string()),
        resources: vec![role],
    })
}

fn fallback_service_role(
    ctx: &EmitContext<'_>,
    role_id: &str,
    service_principal: &str,
    policy: CfExpression,
) -> CfResource {
    let mut role = CfResource::new(role_id.to_string(), "AWS::IAM::Role".to_string());
    role.properties.insert(
        "AssumeRolePolicyDocument".to_string(),
        service_trust_policy([service_principal]),
    );
    role.properties.insert(
        "Policies".to_string(),
        CfExpression::list([CfExpression::object([
            ("PolicyName", CfExpression::from(INLINE_POLICY_NAME)),
            ("PolicyDocument", policy),
        ])]),
    );
    role.properties.insert("Tags".to_string(), tags(ctx));
    role
}

/// Convert `serde_json::Value` (e.g. an IAM policy generated by
/// `alien-permissions`) into [`CfExpression`].
pub fn cf_from_json(value: JsonValue) -> Result<CfExpression> {
    Ok(match value {
        JsonValue::Null => CfExpression::Null,
        JsonValue::Bool(value) => CfExpression::from(value),
        JsonValue::Number(value) => {
            if let Some(integer) = value.as_i64() {
                CfExpression::Integer(integer)
            } else if let Some(number) = value.as_f64() {
                CfExpression::Number(number)
            } else {
                return Err(AlienError::new(ErrorData::TemplateSerializationFailed {
                    format: "CloudFormation expression".to_string(),
                    reason: format!("unsupported JSON number '{value}'"),
                }));
            }
        }
        JsonValue::String(value) => CfExpression::from(value),
        JsonValue::Array(values) => CfExpression::list(
            values
                .into_iter()
                .map(cf_from_json)
                .collect::<Result<Vec<_>>>()?,
        ),
        JsonValue::Object(values) => {
            let mut entries = values.into_iter().collect::<Vec<_>>();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));

            CfExpression::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| Ok((key, cf_from_json(value)?)))
                    .collect::<Result<IndexMap<_, _>>>()?,
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniquify_iam_statement_sids_suffixes_duplicates_without_colliding() {
        let read = |sid: &str, resource: &str| {
            CfExpression::object([
                ("Sid", CfExpression::from(sid)),
                ("Resource", CfExpression::from(resource)),
            ])
        };
        let statements = uniquify_iam_statement_sids(vec![
            read("Read", "arn:a"),
            read("Read", "arn:b"),
            read("Read2", "arn:c"),
            read("Read", "arn:d"),
            // Identical to the first statement: dropped, not suffixed.
            read("Read", "arn:a"),
        ]);

        let sids: Vec<String> = statements
            .into_iter()
            .map(|statement| match statement {
                CfExpression::Object(object) => match object.get("Sid") {
                    Some(CfExpression::String(sid)) => sid.clone(),
                    _ => panic!("statement should have a Sid"),
                },
                _ => panic!("statement should be an object"),
            })
            .collect();

        assert_eq!(sids, ["Read", "Read2", "Read22", "Read3"]);
    }

    #[test]
    fn cf_from_json_sorts_object_keys_for_stable_yaml() {
        let expression = cf_from_json(serde_json::json!({
            "Sid": "Read",
            "Effect": "Allow",
            "Action": ["s3:GetObject"]
        }))
        .expect("json should convert");

        let CfExpression::Object(object) = expression else {
            panic!("expression should be an object");
        };

        let keys = object.keys().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(keys, ["Action", "Effect", "Sid"]);
    }

    fn resolve_policy(value: JsonValue) -> JsonValue {
        match value {
            JsonValue::Object(mut values) if values.contains_key("Fn::Sub") => {
                let substitution = values.remove("Fn::Sub").unwrap();
                let template = match &substitution {
                    JsonValue::String(template) => template,
                    JsonValue::Array(parts) => parts[0].as_str().unwrap(),
                    _ => panic!("unexpected substitution: {substitution}"),
                };
                let resolved = template
                    .replace("${AWS::StackName}", &"s".repeat(40))
                    .replace("${AWS::Region}", "ap-southeast-7")
                    .replace("${AWS::AccountId}", "123456789012")
                    .replace("${AWS::Partition}", "aws")
                    .replace("${ManagingAccountId}", "210987654321")
                    .replace("${!", "${");
                assert!(!resolved.contains("${AWS::"), "{resolved}");
                JsonValue::String(resolved)
            }
            JsonValue::Object(values) => JsonValue::Object(
                values
                    .into_iter()
                    .map(|(key, value)| (key, resolve_policy(value)))
                    .collect(),
            ),
            JsonValue::Array(values) => {
                JsonValue::Array(values.into_iter().map(resolve_policy).collect())
            }
            other => other,
        }
    }

    fn prefix_heavy_statement(index: usize, count: usize) -> CfExpression {
        CfExpression::object([
            ("Sid", CfExpression::from(format!("Read{index}"))),
            ("Effect", CfExpression::from("Allow")),
            ("Action", CfExpression::from("s3:GetObject")),
            (
                "Resource",
                CfExpression::list((0..count).map(|resource| {
                    CfExpression::sub(format!(
                        "arn:aws:s3:::${{AWS::StackName}}-bucket-{index}-{resource}/*"
                    ))
                })),
            ),
        ])
    }

    #[test]
    fn managed_policy_chunking_accounts_for_expanded_prefixes() {
        let statements: Vec<_> = (0..5)
            .map(|index| prefix_heavy_statement(index, 17))
            .collect();
        let original = managed_policy_document(statements.clone());
        // The template fits, but the actual IAM document does not.
        assert!(serde_json::to_string(&original).unwrap().len() < MAX_MANAGED_POLICY_BYTES);
        let resolved = resolve_policy(serde_json::to_value(&original).unwrap());
        assert!(serde_json::to_string(&resolved).unwrap().len() > 6_144);

        let chunks = chunk_managed_policy_statements(statements).unwrap();
        assert!(chunks.len() > 1);
        let mut resolved_statements = Vec::new();
        for chunk in chunks {
            let chunk = resolve_policy(serde_json::to_value(chunk).unwrap());
            assert!(serde_json::to_string(&chunk).unwrap().len() <= 6_144);
            resolved_statements.extend(chunk["Statement"].as_array().unwrap().iter().cloned());
        }
        assert_eq!(
            resolved_statements,
            *resolved["Statement"].as_array().unwrap()
        );
    }

    /// An added statement leaves the packed documents as they are: it joins the last one, or
    /// gets a document of its own when that is full.
    #[test]
    fn an_appended_statement_never_moves_packed_statements() {
        let deny = CfExpression::object([
            ("Sid", CfExpression::from(SIGNING_SETTINGS_DENY_SID)),
            ("Effect", CfExpression::from("Deny")),
        ]);
        let heavy: Vec<CfExpression> = (0..5)
            .map(|index| prefix_heavy_statement(index, 17))
            .collect();

        let roomy = vec![
            managed_policy_document(vec![heavy[0].clone()]),
            managed_policy_document(vec![heavy[1].clone()]),
        ];
        let appended = append_statements(roomy.clone(), vec![deny.clone()]).unwrap();
        assert_eq!(appended.len(), 2);
        assert_eq!(appended[0], roomy[0]);
        assert_eq!(
            appended[1],
            managed_policy_document(vec![heavy[1].clone(), deny.clone()])
        );

        let full = vec![managed_policy_document(heavy.clone())];
        let appended = append_statements(full.clone(), vec![deny.clone()]).unwrap();
        assert_eq!(appended.len(), 2);
        assert_eq!(appended[0], full[0]);
        assert_eq!(appended[1], managed_policy_document(vec![deny.clone()]));

        let (others, denies) = take_statements_with_sid(
            vec![deny.clone(), heavy[0].clone()],
            SIGNING_SETTINGS_DENY_SID,
        );
        assert_eq!((others, denies), (vec![heavy[0].clone()], vec![deny]));
    }

    #[test]
    fn managed_policy_chunking_rejects_statement_that_only_fits_before_expansion() {
        let statement = prefix_heavy_statement(0, 87);
        let template = managed_policy_document(vec![statement.clone()]);
        assert!(serde_json::to_string(&template).unwrap().len() < MAX_MANAGED_POLICY_BYTES);
        let resolved = resolve_policy(serde_json::to_value(template).unwrap());
        assert!(serde_json::to_string(&resolved).unwrap().len() > 6_144);
        let error = chunk_managed_policy_statements(vec![statement]).unwrap_err();
        assert!(error.to_string().contains("too large for a managed policy"));
    }

    #[test]
    fn bounded_catalog_management_policies_fit_after_substitution() {
        let generator = alien_permissions::generators::AwsCloudFormationPermissionsGenerator::new();
        let context = super::super::service_account::permission_context()
            .with_aws_permissions_boundary_arn(
                "arn:aws:iam::${AWS::AccountId}:policy/${AWS::StackName}-deployment-management-boundary"
                    .to_string(),
            );
        let mut statements = Vec::new();
        for id in alien_permissions::list_permission_set_ids() {
            if !id.ends_with("/provision") || id.starts_with("remote-stack-management/") {
                continue;
            }
            let set = alien_permissions::get_permission_set(id).unwrap();
            if set.platforms.aws.is_none() {
                continue;
            }
            let policy = generator
                .generate_policy(set, alien_permissions::BindingTarget::Stack, &context)
                .unwrap();
            for statement in policy.statement {
                statements.push(cf_from_json(serde_json::to_value(statement).unwrap()).unwrap());
            }
        }
        let statements = uniquify_iam_statement_sids(statements);
        let expected = resolve_policy(
            serde_json::to_value(managed_policy_document(statements.clone())).unwrap(),
        );
        let chunks = chunk_managed_policy_statements(statements).unwrap();
        assert!(chunks.len() > 1);
        assert!(
            chunks.len() <= 20,
            "{} managed policies exceed IAM attachment limit",
            chunks.len()
        );
        let mut actual = Vec::new();
        for chunk in chunks {
            let resolved = resolve_policy(serde_json::to_value(chunk).unwrap());
            let size = serde_json::to_string(&resolved).unwrap().len();
            assert!(size <= 6_144, "expanded policy uses {size} bytes");
            actual.extend(resolved["Statement"].as_array().unwrap().iter().cloned());
        }
        // No statement is written twice: each merged statement keeps one unique Sid.
        let sids: std::collections::BTreeSet<&str> = actual
            .iter()
            .map(|statement| statement["Sid"].as_str().unwrap())
            .collect();
        assert_eq!(sids.len(), actual.len());
        // Merged and packed, the documents grant and deny exactly what the statements did.
        assert_eq!(
            expanded(&actual),
            expanded(expected["Statement"].as_array().unwrap())
        );
    }

    /// JSON with object keys sorted, so equal values written in another key order compare equal.
    fn canonical(value: &serde_json::Value) -> String {
        match value {
            serde_json::Value::Object(map) => {
                let sorted: std::collections::BTreeMap<&String, String> = map
                    .iter()
                    .map(|(key, value)| (key, canonical(value)))
                    .collect();
                format!("{sorted:?}")
            }
            serde_json::Value::Array(values) => {
                format!("{:?}", values.iter().map(canonical).collect::<Vec<_>>())
            }
            value => value.to_string(),
        }
    }

    /// Every (effect, action, resource, condition) the statements grant or deny.
    fn expanded(statements: &[serde_json::Value]) -> std::collections::BTreeSet<String> {
        let list = |value: &serde_json::Value| match value {
            serde_json::Value::Array(values) => values.clone(),
            serde_json::Value::Null => Vec::new(),
            value => vec![value.clone()],
        };
        let mut expanded = std::collections::BTreeSet::new();
        for statement in statements {
            let resources = if statement.get("NotResource").is_some() {
                vec![serde_json::json!({ "NotResource": statement["NotResource"] })]
            } else {
                list(&statement["Resource"])
            };
            let actions = if statement.get("NotAction").is_some() {
                vec![serde_json::json!({ "NotAction": statement["NotAction"] })]
            } else {
                list(&statement["Action"])
            };
            for action in &actions {
                for resource in &resources {
                    expanded.insert(format!(
                        "{} {} {} {}",
                        statement["Effect"],
                        canonical(action),
                        canonical(resource),
                        canonical(&statement["Condition"])
                    ));
                }
            }
        }
        expanded
    }

    /// Statements a user split to keep each one within a policy stay split when merging them
    /// would not fit one policy.
    #[test]
    fn a_merge_that_would_not_fit_one_policy_keeps_the_statements_apart() {
        let long = |sid: &str, prefix: &str| {
            CfExpression::object([
                ("Sid", CfExpression::from(sid)),
                ("Effect", CfExpression::from("Allow")),
                (
                    "Action",
                    CfExpression::list(
                        (0..160).map(|n| CfExpression::from(format!("s3:{prefix}Action{n:03}"))),
                    ),
                ),
                ("Resource", CfExpression::from("arn:aws:s3:::bucket/*")),
            ])
        };
        let chunks =
            chunk_managed_policy_statements(vec![long("First", "Get"), long("Second", "Put")])
                .unwrap();
        let statements: Vec<_> = chunks
            .iter()
            .flat_map(|chunk| {
                let value = serde_json::to_value(chunk).unwrap();
                value["Statement"].as_array().unwrap().clone()
            })
            .collect();
        assert_eq!(statements.len(), 2);
    }

    /// Only statements with the same effect, resources and conditions and plain-string actions
    /// merge; anything else that differs keeps them apart.
    #[test]
    fn only_statements_that_differ_in_plain_actions_merge() {
        let statement = |sid: &str, action: CfExpression, extra: Vec<(&str, CfExpression)>| {
            let mut fields = vec![
                ("Sid", CfExpression::from(sid)),
                ("Effect", CfExpression::from("Allow")),
                ("Action", action),
                (
                    "Resource",
                    CfExpression::list([
                        CfExpression::from("arn:aws:s3:::first"),
                        CfExpression::from("arn:aws:s3:::second"),
                    ]),
                ),
            ];
            fields.extend(extra);
            CfExpression::object(fields)
        };
        let get = || CfExpression::from("s3:GetObject");
        let put = || CfExpression::from("s3:PutObject");
        let condition = |value: &str| {
            CfExpression::object([(
                "StringEquals",
                CfExpression::object([("aws:ResourceTag/deployment", CfExpression::from(value))]),
            )])
        };
        let principal =
            |account: &str| CfExpression::object([("AWS", CfExpression::from(account))]);
        let sids = |statements: Vec<CfExpression>| -> Vec<String> {
            merge_statement_actions(statements)
                .unwrap()
                .iter()
                .map(|statement| {
                    let CfExpression::Object(object) = statement else {
                        panic!("statement is not an object");
                    };
                    let CfExpression::String(sid) = &object["Sid"] else {
                        panic!("Sid is not a string");
                    };
                    sid.clone()
                })
                .collect()
        };

        assert_eq!(
            sids(vec![
                statement("A", get(), vec![]),
                statement("B", put(), vec![])
            ]),
            vec!["A"]
        );
        let cases = [
            (
                "a differing Condition",
                statement("B", put(), vec![("Condition", condition("other"))]),
            ),
            (
                "a differing Principal",
                statement("B", put(), vec![("Principal", principal("111111111111"))]),
            ),
            (
                "NotAction",
                CfExpression::object([
                    ("Sid", CfExpression::from("B")),
                    ("Effect", CfExpression::from("Allow")),
                    ("NotAction", put()),
                    (
                        "Resource",
                        CfExpression::list([
                            CfExpression::from("arn:aws:s3:::first"),
                            CfExpression::from("arn:aws:s3:::second"),
                        ]),
                    ),
                ]),
            ),
            (
                "the same resources in another order",
                CfExpression::object([
                    ("Sid", CfExpression::from("B")),
                    ("Effect", CfExpression::from("Allow")),
                    ("Action", put()),
                    (
                        "Resource",
                        CfExpression::list([
                            CfExpression::from("arn:aws:s3:::second"),
                            CfExpression::from("arn:aws:s3:::first"),
                        ]),
                    ),
                ]),
            ),
            (
                "an intrinsic Action",
                statement(
                    "B",
                    CfExpression::object([("Ref", CfExpression::from("ActionParameter"))]),
                    vec![],
                ),
            ),
        ];
        for (case, other) in cases {
            assert_eq!(
                sids(vec![statement("A", get(), vec![]), other]),
                vec!["A", "B"],
                "{case}"
            );
        }
    }

    #[test]
    fn managed_policy_chunking_rejects_a_later_oversized_statement() {
        let statements = vec![
            CfExpression::object([
                ("Effect", CfExpression::from("Allow")),
                ("Action", CfExpression::from("s3:GetObject")),
                ("Resource", CfExpression::from("small-resource")),
            ]),
            CfExpression::object([
                ("Effect", CfExpression::from("Allow")),
                ("Action", CfExpression::from("s3:PutObject")),
                ("Resource", CfExpression::from("x".repeat(6_000))),
            ]),
        ];

        let error = chunk_managed_policy_statements(statements)
            .expect_err("a later oversized statement must not become an unchecked chunk");
        assert!(error.to_string().contains("too large for a managed policy"));
    }
}

/// Notification configuration for a storage resource based on the
/// stack's function triggers. Returns `None` if no functions trigger on
/// this storage.
pub fn storage_notification_configuration(ctx: &EmitContext<'_>) -> Result<Option<CfExpression>> {
    let mut lambda_configurations = Vec::new();
    for (_id, entry) in ctx.stack.resources() {
        let resource_type = entry.config.resource_type();
        let ownership = ownership_policy_for_resource_type(resource_type.as_ref());
        if !ownership.should_emit_in_setup(entry.lifecycle) {
            continue;
        }

        let Some(function) = entry.config.downcast_ref::<Worker>() else {
            continue;
        };
        let Some(function_logical_id) = ctx.name_for(function.id()) else {
            continue;
        };
        for trigger in &function.triggers {
            let alien_core::WorkerTrigger::Storage { storage, events } = trigger else {
                continue;
            };
            if storage.resource_type == Storage::RESOURCE_TYPE && storage.id == ctx.resource_id {
                for event in storage_events(events) {
                    lambda_configurations.push(CfExpression::object([
                        ("Event", CfExpression::from(event)),
                        (
                            "Function",
                            CfExpression::get_att(function_logical_id, "Arn"),
                        ),
                    ]));
                }
            }
        }
    }

    if lambda_configurations.is_empty() {
        Ok(None)
    } else {
        Ok(Some(CfExpression::object([(
            "LambdaConfigurations",
            CfExpression::list(lambda_configurations),
        )])))
    }
}

/// Logical ids of `AWS::Lambda::Permission` resources that the storage
/// notification configuration must depend on (so the bucket isn't created
/// before the permission grants are in place).
pub fn storage_notification_dependencies(ctx: &EmitContext<'_>) -> Vec<String> {
    let mut dependencies = Vec::new();
    for (_id, entry) in ctx.stack.resources() {
        let resource_type = entry.config.resource_type();
        let ownership = ownership_policy_for_resource_type(resource_type.as_ref());
        if !ownership.should_emit_in_setup(entry.lifecycle) {
            continue;
        }

        let Some(function) = entry.config.downcast_ref::<Worker>() else {
            continue;
        };
        let Some(function_logical_id) = ctx.name_for(function.id()) else {
            continue;
        };
        if function.triggers.iter().any(|trigger| {
            matches!(
                trigger,
                alien_core::WorkerTrigger::Storage { storage, .. }
                    if storage.resource_type == Storage::RESOURCE_TYPE && storage.id == ctx.resource_id
            )
        }) {
            dependencies.push(format!(
                "{function_logical_id}StoragePermission{}",
                ctx.resource_id
            ));
        }
    }
    dependencies.sort();
    dependencies
}

fn storage_events(events: &[String]) -> Vec<String> {
    if events.is_empty() {
        return vec!["s3:ObjectCreated:*".to_string()];
    }

    events
        .iter()
        .map(|event| match event.as_str() {
            "created" | "object-created" | "ObjectCreated" => "s3:ObjectCreated:*".to_string(),
            "deleted" | "object-deleted" | "ObjectDeleted" => "s3:ObjectRemoved:*".to_string(),
            other if other.starts_with("s3:") => other.to_string(),
            other => format!("s3:{other}"),
        })
        .collect()
}

/// Service-account roles whose permission profile grants permission sets with
/// this prefix for the resource — directly by resource id or through a `*`
/// wildcard grant.
pub fn resource_permission_owners(
    ctx: &EmitContext<'_>,
    permission_set_prefix: &str,
) -> Vec<(String, Vec<PermissionSetReference>)> {
    let mut owners = Vec::new();
    for (profile_name, profile) in ctx.stack.permission_profiles() {
        let refs = prefixed_permission_refs(profile, ctx.resource_id, permission_set_prefix);
        if refs.is_empty() {
            continue;
        }
        if let Some(role_id) = service_account_role_id(ctx, profile_name) {
            owners.push((role_id, refs));
        }
    }
    owners
}

pub(crate) fn prefixed_permission_refs(
    profile: &PermissionProfile,
    resource_id: &str,
    permission_set_prefix: &str,
) -> Vec<PermissionSetReference> {
    let mut refs = Vec::new();
    let mut seen_ids = HashSet::new();
    for key in [resource_id, "*"] {
        let Some(scoped_refs) = profile.0.get(key) else {
            continue;
        };
        for permission_ref in scoped_refs
            .iter()
            .filter(|permission_ref| permission_ref.id().starts_with(permission_set_prefix))
        {
            if seen_ids.insert(permission_ref.id().to_string()) {
                refs.push(permission_ref.clone());
            }
        }
    }
    refs
}

/// A JSON value as a CloudFormation expression whose strings with `${...}` are `Fn::Sub`.
pub fn sub_json(value: JsonValue) -> CfExpression {
    match value {
        JsonValue::String(text) if text.contains("${") => CfExpression::sub(text),
        JsonValue::String(text) => CfExpression::from(text),
        JsonValue::Array(values) => CfExpression::list(values.into_iter().map(sub_json)),
        JsonValue::Object(values) => CfExpression::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, sub_json(value)))
                .collect(),
        ),
        JsonValue::Bool(value) => CfExpression::from(value),
        JsonValue::Number(number) => match (number.as_i64(), number.as_f64()) {
            (Some(integer), _) => CfExpression::Integer(integer),
            (None, Some(float)) => CfExpression::Number(float),
            (None, None) => CfExpression::String(number.to_string()),
        },
        JsonValue::Null => CfExpression::Null,
    }
}
