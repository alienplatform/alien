//! Shared helpers for GCP Terraform emitters.
//!
//! GCP-specific naming + tagging + identity. Resource names follow GCP's
//! lowercase-hyphenated convention; resource labels (the GCP-side
//! `labels` map) are kebab-case lowercase per the official style guide.
//! IAM bindings flow through service-account members (no domains, no
//! `allAuthenticatedUsers`); Workload Identity bindings flow through the
//! K8s identity overlay.

use crate::{
    block::{attr, block, nested, resource_block},
    emitter::TfFragment,
    expr,
    generator::{DEPLOYMENT_NAME_MAX_LEN, RESOURCE_PREFIX_MAX_LEN},
};
use alien_core::{
    import::EmitContext, ErrorData, PermissionSet, ResourceDefinition, ResourceRef, ResourceType,
    Result, ServiceAccount,
};
use alien_error::{AlienError, Context};
use alien_permissions::{
    generators::{
        gcp_runtime::{
            custom_role_description_ending, custom_role_description_lead,
            GCP_CUSTOM_ROLE_DESCRIPTION_MAX_BYTES,
        },
        GcpBindingTargetScope, GcpCustomRole, GcpIamBinding, GcpRuntimePermissionsGenerator,
    },
    BindingTarget, PermissionContext,
};
use hcl::{
    expr::{BinaryOp, BinaryOperator, Conditional, Expression, FuncCall, Operation},
    structure::{Block, Structure},
    Identifier,
};

/// Namespace the generator puts in role IDs, replaced in the rendered module
/// by `local.gcp_custom_role_prefix`. It is 18 characters, the longest real
/// namespace, so generated suffixes leave room for every real one.
const CUSTOM_ROLE_NAMESPACE_PLACEHOLDER: &str = "local_resource_pre";

/// The deployment name and resource prefix as the generated module reads them.
const DEPLOYMENT_NAME_REF: &str = "${local.deployment_name}";
const RESOURCE_PREFIX_REF: &str = "${local.resource_prefix}";

/// Downcast `ctx.resource.config` to the typed resource definition or
/// return a typed `UnexpectedResourceType` error.
pub fn downcast<'a, T: ResourceDefinition>(
    ctx: &'a EmitContext<'_>,
    expected: ResourceType,
) -> Result<&'a T> {
    ctx.resource.config.downcast_ref::<T>().ok_or_else(|| {
        AlienError::new(ErrorData::UnexpectedResourceType {
            resource_id: ctx.resource_id.to_string(),
            expected,
            actual: ctx.resource.config.resource_type(),
        })
    })
}

/// Look up the precomputed Terraform label for the current emitter
/// context.
pub fn required_label<'a>(ctx: &'a EmitContext<'_>) -> Result<&'a str> {
    ctx.name_for(ctx.resource_id).ok_or_else(|| {
        AlienError::new(ErrorData::GenericError {
            message: format!("missing terraform label for resource '{}'", ctx.resource_id),
        })
    })
}

/// Look up the precomputed label for a referenced resource.
pub fn label_for_ref<'a>(ctx: &'a EmitContext<'_>, reference: &ResourceRef) -> Result<&'a str> {
    ctx.name_for(reference.id()).ok_or_else(|| {
        AlienError::new(ErrorData::GenericError {
            message: format!(
                "missing terraform label for referenced resource '{}'",
                reference.id()
            ),
        })
    })
}

/// `${local.resource_prefix}-{suffix}` HCL template expression for GCP
/// resource names. GCP names are lowercase-hyphenated already so this
/// matches AWS/Azure conventions byte-for-byte.
pub fn resource_prefix_template(suffix: &str) -> Expression {
    expr::template(format!("${{local.resource_prefix}}-{suffix}"))
}

/// GCP service-account IDs are capped at 30 chars and must start with a
/// letter and end with an alphanumeric character. Keep a readable prefix and
/// append an 8-char hash of the full resource identity so long resource
/// ids like `artifact-registry-pull` and `artifact-registry-push` do not
/// collide after truncation.
pub fn service_account_id_template(suffix: &str) -> Expression {
    expr::raw(format!(
        "format(\"%s-%s\", trim(substr(replace(lower(format(\"a-%s-{suffix}\", local.resource_prefix)), \"_\", \"-\"), 0, 21), \"-\"), substr(sha1(replace(lower(format(\"%s-{suffix}\", local.resource_prefix)), \"_\", \"-\")), 0, 8))"
    ))
}

/// Sanitized full Artifact Registry repository ID before length capping.
pub fn artifact_registry_repository_full_id_template(suffix: &str) -> Expression {
    expr::raw(format!(
        "replace(lower(format(\"%s-{suffix}\", local.resource_prefix)), \"_\", \"-\")"
    ))
}

/// GCP Artifact Registry repository IDs are capped at 63 chars. Keep
/// the readable deployment-prefixed name when it fits; otherwise keep a
/// deterministic prefix and append an 8-char hash of the full name.
pub fn artifact_registry_repository_id_from_local(local_name: &str) -> Expression {
    expr::raw(format!(
        "length(local.{local_name}) <= 63 ? local.{local_name} : format(\"%s-%s\", trim(substr(local.{local_name}, 0, 54), \"-\"), substr(sha1(local.{local_name}), 0, 8))"
    ))
}

/// Standard labels block for GCP. GCP labels must be lowercase kebab-case for
/// both keys and values, max 63 chars.
pub fn labels(ctx: &EmitContext<'_>, alien_resource_type: &'static str) -> Expression {
    let resource_id_label = sanitize_label_value(ctx.resource_id);
    expr::object([
        ("managed-by", Expression::String("setup".to_string())),
        ("deployment", expr::raw("local.resource_prefix")),
        ("resource", Expression::String(resource_id_label)),
        (
            "resource-type",
            Expression::String(alien_resource_type.to_string()),
        ),
    ])
}

/// GCP labels disallow `_`, uppercase, and dots. Replace each invalid
/// char with `-` and lowercase the rest. Truncate to 63 characters per
/// GCP's hard limit.
pub fn sanitize_label_value(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    if out.len() > 63 {
        out.truncate(63);
    }
    out
}

/// Look up the IAM service-account email expression for an Alien
/// `service-account` resource by permissions profile name (the
/// `<profile>-sa` convention used across cloud emitters).
pub fn service_account_email(ctx: &EmitContext<'_>, profile_name: &str) -> Option<Expression> {
    service_account_attribute(ctx, profile_name, "email")
}

/// Look up the fully-qualified IAM service-account resource name for an Alien
/// `service-account` resource. Some GCP APIs, including Cloud Build triggers,
/// require `projects/{project}/serviceAccounts/{account}` instead of the bare
/// email address accepted by Cloud Run and Eventarc.
pub fn service_account_name(ctx: &EmitContext<'_>, profile_name: &str) -> Option<Expression> {
    service_account_attribute(ctx, profile_name, "name")
}

fn service_account_attribute(
    ctx: &EmitContext<'_>,
    profile_name: &str,
    attribute: &'static str,
) -> Option<Expression> {
    let service_account_id = format!("{profile_name}-sa");
    let (_id, entry) = ctx
        .stack
        .resources()
        .find(|(id, _entry)| id.as_str() == service_account_id)?;
    entry.config.downcast_ref::<ServiceAccount>()?;
    let label = ctx.name_for(&service_account_id)?;
    Some(expr::traversal([
        "google_service_account",
        label,
        attribute,
    ]))
}

/// Build a `google_project_iam_member` block binding `role` to
/// `member`. `label` is the Terraform resource label (e.g.
/// `<sa>_storage_<bucket>_object_admin`).
pub fn project_iam_member(label: &str, role: &str, member: Expression) -> Block {
    resource_block(
        "google_project_iam_member",
        label,
        [
            attr("project", expr::raw("var.gcp_project")),
            attr("role", Expression::String(role.to_string())),
            attr("member", member),
        ],
    )
}

/// Build a `<resource>_iam_member` block — same shape as
/// `google_project_iam_member` but scoped to one resource. The block's
/// resource type and any non-standard attributes (e.g. `bucket`,
/// `topic`, `secret_id`) are passed in via `body`.
pub fn resource_iam_member(
    resource_type: &str,
    label: &str,
    body: impl IntoIterator<Item = Structure>,
) -> Block {
    resource_block(resource_type, label, body)
}

/// `serviceAccount:${<resource>.<label>.email}` member expression
/// pointing at a Terraform-emitted `google_service_account`. Renders
/// as a quoted template without losing the embedded interpolation.
pub fn service_account_member_for_label(label: &str) -> Expression {
    expr::template(format!(
        "serviceAccount:${{google_service_account.{label}.email}}"
    ))
}

/// `serviceAccount:${var.<variable>}` member expression for a
/// caller-supplied service-account variable.
pub fn service_account_member_for_var(variable: &str) -> Expression {
    expr::template(format!("serviceAccount:${{var.{variable}}}"))
}

/// Build a `PermissionContext` shared by every generator call. `label`
/// identifies the declared service-account resource; its account ID expression
/// supplies the executing identity without deriving it from a label.
/// Concrete project / region values are surfaced
/// as `var.gcp_project` / `var.gcp_region` so the rendered HCL stays
/// parameterised — the runtime generator interpolates them at apply
/// time, exactly the same way the controller does.
pub fn permission_context(label: &str, _stack_name: &str) -> PermissionContext {
    PermissionContext::new()
        .with_stack_prefix(RESOURCE_PREFIX_REF.to_string())
        .with_gcp_custom_role_namespace(CUSTOM_ROLE_NAMESPACE_PLACEHOLDER)
        .with_deployment_name(DEPLOYMENT_NAME_REF.to_string())
        .with_project_name("${var.gcp_project}".to_string())
        .with_project_number("${data.google_project.current.number}".to_string())
        .with_region("${var.gcp_region}".to_string())
        .with_service_account_name(format!("${{google_service_account.{label}.account_id}}"))
}

/// Declare that the IAM bindings appended to `fragment` from `appended_from`
/// on carry `enabled_when`'s gate, and only those.
///
/// The calls that emit bindings also emit the custom roles those bindings
/// reference. Custom roles are shared project-wide and carry their own
/// `var.gcp_manage_custom_roles` count, so one resource's gate must not reach
/// them: a second count conflicts, and declining this resource would delete
/// roles its siblings still hold. The fragment's own shared classification is
/// what keeps them out.
///
/// Every emitter that grants against a gated resource has to call this,
/// including registered extension emitters outside this crate — which is why
/// it is public. Declaring by range rather than threading a gate through every
/// shared IAM helper is what lets ungated resources call the same helpers.
///
/// The generator installs the count and records the addresses, so these
/// bindings sit inside the same reference rewrite and rendered-output scan as
/// any other gated block — they no longer depend on nothing ever referencing
/// them. It does so before coalescing duplicate cloud memberships, which needs
/// every contributor's gate already in place.
pub fn gate_bindings(fragment: &mut TfFragment, appended_from: usize, enabled_when: Option<&str>) {
    fragment.mark_gated_from(appended_from, enabled_when);
}

/// Emit a GCP custom role plus IAM bindings for `permission_set`.
pub fn emit_custom_role_and_bindings(
    fragment: &mut TfFragment,
    sa_label: &str,
    member_override: &Expression,
    permission_set: &PermissionSet,
    context: &PermissionContext,
) -> Result<()> {
    emit_custom_role_and_bindings_for_target(
        fragment,
        sa_label,
        member_override,
        permission_set,
        context,
        BindingTarget::Stack,
    )
}

pub fn emit_custom_role_and_bindings_for_target(
    fragment: &mut TfFragment,
    sa_label: &str,
    member_override: &Expression,
    permission_set: &PermissionSet,
    context: &PermissionContext,
    target: BindingTarget,
) -> Result<()> {
    if permission_set.platforms.gcp.is_none() {
        return Ok(());
    }

    let generator = GcpRuntimePermissionsGenerator::new();

    let grant_plan = generator
        .generate_grant_plan(permission_set, target, context)
        .context(ErrorData::GenericError {
            message: format!(
                "failed to generate GCP IAM grant plan for permission set '{}'",
                permission_set.id
            ),
        })?;
    let mut bindings = grant_plan.bindings_for_target(GcpBindingTargetScope::Project);
    bindings.extend(grant_plan.bindings_for_target(GcpBindingTargetScope::ServiceAccount));
    let custom_roles = emit_custom_roles_for_bindings(fragment, &grant_plan, &bindings)?;

    for (idx, binding) in bindings.into_iter().enumerate() {
        let role = role_expression_for_binding(&binding.role, &custom_roles)?;
        let role_label = binding_label_for_role(&binding.role, &custom_roles)?;
        let binding_label = format!("{role_label}_{sa_label}_binding_{idx}",);
        push_iam_member(fragment, &binding_label, role, member_override, &binding)?;
    }

    Ok(())
}

/// Emit the custom role definitions selected by these bindings.
pub fn emit_custom_roles_for_bindings(
    fragment: &mut TfFragment,
    grant_plan: &alien_permissions::generators::GcpGrantPlan,
    bindings: &[GcpIamBinding],
) -> Result<Vec<GcpCustomRole>> {
    let custom_roles = grant_plan.custom_roles_for_bindings(bindings);
    emit_selected_custom_roles(fragment, &custom_roles)?;
    Ok(custom_roles)
}

fn emit_selected_custom_roles(
    fragment: &mut TfFragment,
    custom_roles: &[GcpCustomRole],
) -> Result<()> {
    for custom_role in custom_roles {
        let role_label = custom_role_label(custom_role);
        let role_id = custom_role_id_template(custom_role);

        // Shared: the role is project-wide and carries its own
        // `gcp_manage_custom_roles` count, so a resource's gate must never
        // reach it — declining one resource would delete a role its siblings
        // still hold.
        fragment.push_shared_resource(resource_block(
            "google_project_iam_custom_role",
            &role_label,
            [
                attr("count", expr::raw("var.gcp_manage_custom_roles ? 1 : 0")),
                attr("project", expr::raw("var.gcp_project")),
                attr("role_id", role_id),
                attr("title", expr::template(custom_role.title.clone())),
                attr(
                    "description",
                    custom_role_description_expression(&custom_role.description)?,
                ),
                attr("stage", Expression::String(custom_role.stage.clone())),
                attr(
                    "permissions",
                    Expression::Array(
                        custom_role
                            .included_permissions
                            .iter()
                            .map(|p| Expression::String(p.clone()))
                            .collect(),
                    ),
                ),
            ],
        ));
    }
    Ok(())
}

/// A custom role's `description`, which the generator renders with the deployment name and
/// resource prefix as references. Where those values could take it past Google Cloud's limit,
/// Terraform picks the form at apply time, as `GcpRuntimePermissionsGenerator` does with the
/// values it knows: the full text while it fits, then without the deployment name, then with
/// the description cut. Elsewhere it stays the plain text.
fn custom_role_description_expression(description: &str) -> Result<Expression> {
    let longest = description
        .replace(DEPLOYMENT_NAME_REF, &"n".repeat(DEPLOYMENT_NAME_MAX_LEN))
        .replace(RESOURCE_PREFIX_REF, &"p".repeat(RESOURCE_PREFIX_MAX_LEN))
        .len();
    if longest <= GCP_CUSTOM_ROLE_DESCRIPTION_MAX_BYTES {
        return Ok(expr::template(description));
    }
    let ending = custom_role_description_ending(RESOURCE_PREFIX_REF);
    let body = description
        .strip_prefix(&custom_role_description_lead(DEPLOYMENT_NAME_REF))
        .and_then(|rest| rest.strip_suffix(&ending))
        .filter(|body| !body.contains("${"))
        .ok_or_else(|| {
            AlienError::new(ErrorData::GenericError {
                message: format!(
                    "GCP custom role description '{description}' does not have the form the length check expects"
                ),
            })
        })?;
    let length_of = |name: &str| -> Expression {
        FuncCall::builder(Identifier::sanitized("length"))
            .arg(expr::traversal(["local", name]))
            .build()
            .into()
    };
    let number = |value: usize| Expression::Number((value as u64).into());
    // Byte counts of the text around the two values, which Terraform adds to their lengths.
    // The module accepts only ASCII names and prefixes, so their characters are bytes.
    let full_fixed = description.len() - DEPLOYMENT_NAME_REF.len() - RESOURCE_PREFIX_REF.len();
    let ending_fixed = ending.len() - RESOURCE_PREFIX_REF.len();
    let fits = Operation::from(BinaryOp::new(
        Operation::from(BinaryOp::new(
            length_of("deployment_name"),
            BinaryOperator::Plus,
            length_of("resource_prefix"),
        )),
        BinaryOperator::LessEq,
        number(GCP_CUSTOM_ROLE_DESCRIPTION_MAX_BYTES.saturating_sub(full_fixed)),
    ));
    let without_name = if body.len() + ending_fixed + RESOURCE_PREFIX_MAX_LEN
        <= GCP_CUSTOM_ROLE_DESCRIPTION_MAX_BYTES
    {
        expr::template(format!("{body}{ending}"))
    } else if body.is_ascii() {
        FuncCall::builder(Identifier::sanitized("join"))
            .arg(Expression::String(String::new()))
            .arg(Expression::Array(vec![
                FuncCall::builder(Identifier::sanitized("substr"))
                    .arg(Expression::String(body.to_string()))
                    .arg(number(0))
                    .arg(Operation::from(BinaryOp::new(
                        number(GCP_CUSTOM_ROLE_DESCRIPTION_MAX_BYTES.saturating_sub(ending_fixed)),
                        BinaryOperator::Minus,
                        length_of("resource_prefix"),
                    )))
                    .build()
                    .into(),
                expr::template(ending),
            ]))
            .build()
            .into()
    } else {
        // `substr` counts characters, not bytes, so text with wider characters is cut here for
        // each prefix length the module accepts, at the byte the generator cuts it.
        let cuts = (0..=RESOURCE_PREFIX_MAX_LEN)
            .map(|prefix_len| {
                let mut end = body.len().min(
                    GCP_CUSTOM_ROLE_DESCRIPTION_MAX_BYTES.saturating_sub(ending_fixed + prefix_len),
                );
                while !body.is_char_boundary(end) {
                    end -= 1;
                }
                Expression::String(body[..end].to_string())
            })
            .collect();
        FuncCall::builder(Identifier::sanitized("join"))
            .arg(Expression::String(String::new()))
            .arg(Expression::Array(vec![
                FuncCall::builder(Identifier::sanitized("element"))
                    .arg(Expression::Array(cuts))
                    .arg(length_of("resource_prefix"))
                    .build()
                    .into(),
                expr::template(ending),
            ]))
            .build()
            .into()
    };
    Ok(Conditional::new(fits, expr::template(description), without_name).into())
}

pub(crate) fn custom_role_label(custom_role: &GcpCustomRole) -> String {
    let suffix = custom_role_suffix(custom_role);
    format!("gcp_role_{}", suffix.replace('-', "_"))
}

pub(crate) fn binding_label_role_segment(role: &str) -> String {
    if let Some(predefined) = role.strip_prefix("roles/") {
        return predefined
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() {
                    ch.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
    }
    role.rsplit('/').next().unwrap_or(role).replace('-', "_")
}

/// Return the canonical Terraform label for a predefined or generated role.
pub fn binding_label_for_role(role: &str, custom_roles: &[GcpCustomRole]) -> Result<String> {
    if role.starts_with("roles/") {
        return Ok(binding_label_role_segment(role));
    }

    let custom_role = custom_role_for_binding(role, custom_roles)?;
    Ok(custom_role_label(custom_role))
}

/// Resolve a binding role to its predefined name or generated Terraform reference.
pub fn role_expression_for_binding(
    role: &str,
    custom_roles: &[GcpCustomRole],
) -> Result<Expression> {
    if role.starts_with("roles/") {
        return Ok(Expression::String(role.to_string()));
    }

    let custom_role = custom_role_for_binding(role, custom_roles)?;
    let role_label = custom_role_label(custom_role);
    let suffix = custom_role_suffix(custom_role);
    Ok(expr::raw(format!(
        "var.gcp_manage_custom_roles ? google_project_iam_custom_role.{role_label}[0].name : format(\"projects/%s/roles/role_%s_{suffix}\", var.gcp_project, local.gcp_custom_role_prefix)"
    )))
}

fn custom_role_for_binding<'a>(
    role: &str,
    custom_roles: &'a [GcpCustomRole],
) -> Result<&'a GcpCustomRole> {
    custom_roles
        .iter()
        .find(|custom_role| custom_role.name == role)
        .ok_or_else(|| {
            AlienError::new(ErrorData::GenericError {
                message: format!("missing generated custom role for GCP binding '{role}'"),
            })
        })
}

fn custom_role_id_template(custom_role: &GcpCustomRole) -> Expression {
    let suffix = custom_role_suffix(custom_role);
    expr::raw(format!(
        "format(\"role_%s_{suffix}\", local.gcp_custom_role_prefix)"
    ))
}

fn custom_role_suffix(custom_role: &GcpCustomRole) -> String {
    custom_role
        .role_id
        .strip_prefix(&format!("role_{CUSTOM_ROLE_NAMESPACE_PLACEHOLDER}_"))
        .unwrap_or(&custom_role.role_id)
        .to_string()
}

pub(crate) fn push_iam_member(
    fragment: &mut TfFragment,
    binding_label: &str,
    role: Expression,
    member_override: &Expression,
    binding: &GcpIamBinding,
) -> Result<()> {
    let mut body: Vec<Structure> =
        vec![attr("role", role), attr("member", member_override.clone())];

    let resource_type = match binding.target {
        GcpBindingTargetScope::Project => {
            body.insert(0, attr("project", expr::raw("var.gcp_project")));
            "google_project_iam_member"
        }
        GcpBindingTargetScope::ServiceAccount => {
            let target = binding.target_resource_name.as_ref().ok_or_else(|| {
                AlienError::new(ErrorData::GenericError {
                    message: "Service-account IAM binding is missing its explicit target"
                        .to_string(),
                })
            })?;
            body.insert(
                0,
                attr("service_account_id", expr::template(target.clone())),
            );
            "google_service_account_iam_member"
        }
        GcpBindingTargetScope::CurrentResource => {
            return Err(AlienError::new(ErrorData::GenericError {
                message: format!(
                    "cannot emit generic resource-level GCP IAM binding for role '{}'",
                    binding.role
                ),
            }));
        }
    };

    if let Some(condition) = &binding.condition {
        // The expression has already been interpolated by
        // `GcpRuntimePermissionsGenerator` against the Terraform-side
        // permission context (`local.resource_prefix` / `var.gcp_project` /
        // `var.gcp_region`). Escape CEL string quotes but leave Terraform
        // `${...}` interpolation intact for apply time.
        body.push(nested(block(
            "condition",
            [
                attr("title", Expression::String(condition.title.clone())),
                attr(
                    "description",
                    Expression::String(condition.description.clone()),
                ),
                attr(
                    "expression",
                    expr::template(escape_template_string_body(&condition.expression)),
                ),
            ],
        )));
    }

    fragment
        .resource_blocks
        .push(resource_block(resource_type, binding_label, body));
    Ok(())
}

fn escape_template_string_body(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{evaluate_with_locals, evaluate_with_prefix as evaluate};
    use alien_core::gcp_naming::gcp_service_account_id;
    use alien_permissions::{get_permission_set, list_permission_set_ids};

    /// The verifier derives a function's account from `gcp_service_account_id`, so it must
    /// name the account setup creates, short prefix or long.
    #[test]
    fn setup_names_a_service_account_as_gcp_service_account_id_does() {
        for (resource_prefix, label) in [
            ("acme-prod", "execution_sa"),
            ("acme-production-eu", "execution_sa"),
            ("ab", "reader_sa"),
            ("acme-prod-x", "verifier"),
            ("Acme_Prod", "artifact_registry_pull"),
        ] {
            assert_eq!(
                evaluate(resource_prefix, &service_account_id_template(label)),
                gcp_service_account_id(resource_prefix, label),
                "{resource_prefix} {label}"
            );
        }
    }

    /// A custom role's description is checked by the runtime generator when management
    /// converges the role, so Terraform must apply the same text for the same deployment name
    /// and resource prefix, or every converge would rewrite it.
    #[test]
    fn setup_fits_a_custom_role_description_as_the_runtime_generator_does() {
        let mut sets: Vec<PermissionSet> = list_permission_set_ids()
            .into_iter()
            .map(|id| get_permission_set(id).expect("listed set"))
            .filter(|set| set.platforms.gcp.is_some())
            .cloned()
            .collect();
        // Still past the limit without the deployment name, so it is cut.
        let mut long = get_permission_set("sandbox/private-endpoint")
            .expect("set exists")
            .clone();
        long.id = "test/long-description".to_string();
        long.platforms.gcp.as_mut().expect("gcp")[0].description = Some("d".repeat(260));
        sets.push(long.clone());
        // Two-byte characters, which fit whole with a short name and prefix and are cut with a
        // long prefix.
        for (id, count) in [
            ("test/non-ascii-fits-short", 121),
            ("test/non-ascii-cut", 125),
        ] {
            let mut wide = long.clone();
            wide.id = id.to_string();
            wide.platforms.gcp.as_mut().expect("gcp")[0].description = Some("é".repeat(count));
            sets.push(wide);
        }

        let generator = GcpRuntimePermissionsGenerator::new();
        let mut fitted = Vec::new();
        for set in &sets {
            let roles = generator
                .generate_custom_roles(set, &permission_context("sa", "s"))
                .unwrap_or_else(|e| panic!("{}: {e}", set.id));
            for (index, role) in roles.iter().enumerate() {
                let expression = custom_role_description_expression(&role.description)
                    .expect("description renders");
                if matches!(expression, Expression::Conditional(_)) {
                    let fixed = role.description.len()
                        - DEPLOYMENT_NAME_REF.len()
                        - RESOURCE_PREFIX_REF.len();
                    let most = GCP_CUSTOM_ROLE_DESCRIPTION_MAX_BYTES - fixed;
                    fitted.push((set, index, expression, most));
                }
            }
        }
        // The roles whose description can pass 300 bytes for some accepted name and prefix.
        let mut fitted_roles: Vec<String> = fitted
            .iter()
            .map(|(set, index, _, _)| format!("{}#{index}", set.id))
            .collect();
        fitted_roles.sort();
        assert_eq!(
            fitted_roles,
            [
                "compute-cluster/execute#0",
                "compute-cluster/execute#1",
                "compute-cluster/execute#2",
                "compute-cluster/provision#0",
                "compute-cluster/provision#1",
                "compute-cluster/provision#2",
                "compute-cluster/provision#3",
                "container/management#0",
                "container/management#1",
                "container/provision#0",
                "container/provision#1",
                "container/provision#2",
                "container/provision#3",
                "sandbox/private-endpoint#0",
                "sandbox/templates#0",
                "test/long-description#0",
                "test/non-ascii-cut#0",
                "test/non-ascii-fits-short#0",
                "worker/provision#0",
            ]
        );

        // For each role, a name and prefix whose lengths add up to exactly the most that
        // keeps the deployment name, and one more, with the default 9-character prefix
        // where the name allows it; plus a short pair, a usual pair and the longest the module
        // accepts.
        let default_prefix = "a1b2c3d4e";
        let mut lengths = vec![
            (2, default_prefix.len()),
            // An odd prefix length, so the cut lands inside a two-byte character.
            (2, RESOURCE_PREFIX_MAX_LEN - 1),
            (17, default_prefix.len()),
            (DEPLOYMENT_NAME_MAX_LEN, RESOURCE_PREFIX_MAX_LEN),
        ];
        for (_, _, _, most) in &fitted {
            for sum in [*most, most + 1] {
                let name_fits = |prefix: usize| {
                    sum.checked_sub(prefix)
                        .filter(|name| (2..=DEPLOYMENT_NAME_MAX_LEN).contains(name))
                };
                let prefix = if name_fits(default_prefix.len()).is_some() {
                    default_prefix.len()
                } else {
                    sum.saturating_sub(DEPLOYMENT_NAME_MAX_LEN)
                        .clamp(3, RESOURCE_PREFIX_MAX_LEN)
                };
                let name = name_fits(prefix).expect("every limit is reachable");
                lengths.push((name, prefix));
            }
        }
        lengths.sort();
        lengths.dedup();
        let names_and_prefixes: Vec<(String, String)> = lengths
            .into_iter()
            .map(|(name, prefix)| {
                let prefix = if prefix == default_prefix.len() {
                    default_prefix.to_string()
                } else {
                    "p".repeat(prefix)
                };
                ("n".repeat(name), prefix)
            })
            .collect();
        for (name, prefix) in names_and_prefixes
            .iter()
            .map(|(n, p)| (n.as_str(), p.as_str()))
        {
            let context = PermissionContext::new()
                .with_stack_prefix(prefix.to_string())
                .with_deployment_name(name.to_string())
                .with_project_name("project".to_string())
                .with_project_number("123".to_string())
                .with_region("us-central1".to_string())
                .with_service_account_name("sa".to_string());
            let expressions = Expression::Array(
                fitted
                    .iter()
                    .map(|(_, _, expression, _)| expression.clone())
                    .collect(),
            );
            let applied: Vec<String> = serde_json::from_str(&evaluate_with_locals(
                &[("deployment_name", name), ("resource_prefix", prefix)],
                &FuncCall::builder(Identifier::sanitized("jsonencode"))
                    .arg(expressions)
                    .build()
                    .into(),
            ))
            .expect("a list of strings");
            for ((set, index, _, _), applied) in fitted.iter().zip(applied) {
                let runtime = &generator
                    .generate_custom_roles(set, &context)
                    .expect("runtime roles")[*index]
                    .description;
                assert_eq!(&applied, runtime, "{} {name} {prefix}", set.id);
                assert!(applied.len() <= GCP_CUSTOM_ROLE_DESCRIPTION_MAX_BYTES);
            }
        }
    }
}
