use crate::action::{ActionDef, ActionKind};
use crate::actor::{Actor, ActorId};
use crate::data_layer::Sort;
use crate::error::{Error, Result};
use crate::expr::{
    BinaryOp, BuiltinFn, EvalContext, Expr, ExprSource, PlanNode, ProjectedExpr, TemplateEnv,
    TrustLevel, UnaryOp, bind_filled_and_type, eval_expr,
};
use crate::filter::Filter;
use crate::resource::{AttrType, ResourceDef};
use crate::value::{ConstValue, FieldMap, Value};

#[derive(Clone, Copy, Debug)]
pub struct PolicyDef {
    pub bypass: bool,
    pub when: PolicyWhen,
    pub checks: &'static [PolicyEffect],
}

impl PolicyDef {
    pub const fn when(when: PolicyWhen, checks: &'static [PolicyEffect]) -> Self {
        Self {
            bypass: false,
            when,
            checks,
        }
    }

    pub const fn bypass(when: PolicyWhen, checks: &'static [PolicyEffect]) -> Self {
        Self {
            bypass: true,
            when,
            checks,
        }
    }

    pub fn applies(&self, action: &ActionDef) -> bool {
        self.when.matches(action)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum PolicyWhen {
    Always,
    ActionType(ActionKind),
    ActionName(&'static str),
}

impl PolicyWhen {
    pub fn matches(&self, action: &ActionDef) -> bool {
        match self {
            Self::Always => true,
            Self::ActionType(kind) => action.kind == *kind,
            Self::ActionName(name) => action.name == *name,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FieldPolicyDef {
    pub field: &'static str,
    pub checks: &'static [PolicyEffect],
}

impl FieldPolicyDef {
    pub const fn new(field: &'static str, checks: &'static [PolicyEffect]) -> Self {
        Self { field, checks }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum PolicyEffect {
    AuthorizeIf(Check),
    AuthorizeUnless(Check),
    ForbidIf(Check),
    ForbidUnless(Check),
}

#[derive(Clone, Copy, Debug)]
pub enum Check {
    Always,
    ActorPresent,
    RelatesToActor {
        field: &'static str,
    },
    ActorAttributeEquals {
        attr: &'static str,
        value: ConstValue,
    },
    /// Arbitrary Ash expression check (replaces `Check::IsNil` and `Check::Eq`).
    Expr(ExprSource),
    And(&'static [Check]),
    Or(&'static [Check]),
}

/// The filter `actor`'s read of `resource` through `action` must hold, or none.
///
/// Policies that settle against the actor alone, before any record is looked at, are decided
/// as Ash decides them: a read that no policy lets this actor make is `Forbidden`, not an
/// empty list. A check that reads the actor (`actor_present`, `relates_to(field)`,
/// `actor_eq(..)`) is false when there's no actor, so an anonymous read of a resource whose
/// policies all ask for one is `Forbidden`; and so is a read by an actor whose attributes
/// match no `authorize_if`. What depends on the record (`relates_to(field)` for an actor,
/// `is_nil(field)`) is left to the filter, which keeps the rows it holds for.
pub fn compile_read_filter(
    resource: &ResourceDef,
    action: &ActionDef,
    actor: Option<&Actor>,
) -> Result<Option<Filter>> {
    let env = TemplateEnv::empty().with_actor(actor);
    compile_read_filter_with_env(resource, action, &env)
}

pub fn compile_read_filter_with_env(
    resource: &ResourceDef,
    action: &ActionDef,
    env: &TemplateEnv<'_>,
) -> Result<Option<Filter>> {
    if env.actor.is_some_and(Actor::is_system) || resource.policies.is_empty() {
        return Ok(None);
    }

    let applicable: Vec<_> = resource
        .policies
        .iter()
        .filter(|policy| policy.applies(action))
        .collect();
    if applicable.is_empty() {
        return Err(Error::Forbidden);
    }

    let filter = combine_policy_filters(resource, &applicable, env)?;
    if filter.is_true() {
        Ok(None)
    } else if filter.is_false() {
        // A filter that holds for no record, whatever the records are, is a read the
        // policies forbid: Ash's static `forbidden`.
        Err(Error::Forbidden)
    } else {
        Ok(Some(filter))
    }
}

pub fn authorize_write(
    resource: &ResourceDef,
    action: &ActionDef,
    actor: Option<&Actor>,
    record: Option<&FieldMap>,
) -> Result<()> {
    let env = TemplateEnv::empty().with_actor(actor);
    authorize_write_with_env(resource, action, &env, record)
}

pub fn authorize_write_with_env(
    resource: &ResourceDef,
    action: &ActionDef,
    env: &TemplateEnv<'_>,
    record: Option<&FieldMap>,
) -> Result<()> {
    if env.actor.is_some_and(Actor::is_system) || resource.policies.is_empty() {
        return Ok(());
    }

    let applicable: Vec<_> = resource
        .policies
        .iter()
        .filter(|policy| policy.applies(action))
        .collect();
    if applicable.is_empty() {
        return Err(Error::Forbidden);
    }

    // Policies run in declaration order, matching Ash's `fold_policies/2`:
    // every normal policy before a deciding bypass must pass, a bypass that
    // authorizes skips the policies after it, a bypass that doesn't is ignored,
    // and at least one normal policy (or a passing bypass) must apply.
    let mut normal_policy_applied = false;
    for policy in applicable {
        let allowed = eval_policy(resource, policy, env, record)?;
        if policy.bypass {
            if allowed {
                return Ok(());
            }
        } else {
            normal_policy_applied = true;
            if !allowed {
                return Err(Error::Forbidden);
            }
        }
    }

    if normal_policy_applied {
        Ok(())
    } else {
        Err(Error::Forbidden)
    }
}

/// Combines applicable policies in declaration order, matching Ash's
/// `Ash.Policy.Policy.fold_policies/2` + `close_policy_fold/1`:
/// folding right-to-left over `(one_matched, all_match)` starting at `(false, true)`.
fn combine_policy_filters(
    resource: &ResourceDef,
    applicable: &[&PolicyDef],
    env: &TemplateEnv<'_>,
) -> Result<Filter> {
    let mut one_matched = Filter::false_();
    let mut all_match = Filter::true_();
    for policy in applicable.iter().rev() {
        let filter = policy_to_filter(resource, policy, env)?;
        if policy.bypass {
            one_matched = Filter::or([filter.clone(), one_matched]);
            all_match = Filter::or([filter, all_match]);
        } else {
            one_matched = Filter::true_();
            all_match = Filter::and([filter, all_match]);
        }
    }
    Ok(Filter::and([one_matched, all_match]))
}

fn policy_to_filter(
    resource: &ResourceDef,
    policy: &PolicyDef,
    env: &TemplateEnv<'_>,
) -> Result<Filter> {
    effects_to_filter_with_env(resource, policy.checks, env)
}

/// The expression that holds precisely on records where `expr` (compiled from a [`Check`])
/// does not hold, including rows where `expr` evaluates to SQL `NULL` (unknown).
pub(crate) fn negate_check_expr(expr: Expr) -> Expr {
    match expr {
        Expr::Lit(Value::Bool(true)) => Expr::false_(),
        Expr::Lit(Value::Bool(false)) | Expr::Lit(Value::Null) => Expr::true_(),
        e if !e.can_return_nil() => !e,
        // Preserve index-friendly `IS NULL OR NOT (field = val)` for simple equality checks.
        Expr::Binary {
            op: BinaryOp::Eq,
            left,
            right,
        } if matches!(left.as_ref(), Expr::Ref(r) if r.path.is_empty())
            && matches!(right.as_ref(), Expr::Lit(v) if !v.is_null()) =>
        {
            let is_nil = (*left).clone().is_nil();
            Expr::or([
                is_nil,
                !Expr::Binary {
                    op: BinaryOp::Eq,
                    left,
                    right,
                },
            ])
        }
        Expr::And(parts) => Expr::or(parts.into_iter().map(negate_check_expr)),
        Expr::Or(parts) => Expr::and(parts.into_iter().map(negate_check_expr)),
        // General form for arbitrary nullable expressions:
        // true -> false, false -> true, null -> true.
        other => Expr::not_true(other),
    }
}

fn negate_check_filter(filter: Filter) -> Filter {
    Filter::from_expr(negate_check_expr(filter.into_expr()))
}

/// A check as a filter, or a check that can't be evaluated for this actor and resource.
/// A check that can't be evaluated fails closed: it grants nothing and forbids
/// everything, so a `forbid_if` on a field no actor key fits never lets the record
/// through.
enum CheckOutcome {
    Filter(Filter),
    Unsupported,
}

/// The records `effects` allow `actor`, as a filter: what [`eval_policy_effects`] decides
/// record by record.
///
/// Clauses apply in declaration order (Ash's `Ash.Policy.Policy.policies_expression/1`):
/// the first clause that decides wins, and if no clause decides, the policy denies
/// (`Filter::false_()`).
#[cfg(test)]
pub fn effects_to_filter(
    resource: &ResourceDef,
    effects: &[PolicyEffect],
    actor: Option<&Actor>,
) -> Result<Filter> {
    let env = TemplateEnv::empty().with_actor(actor);
    effects_to_filter_with_env(resource, effects, &env)
}

pub fn effects_to_filter_with_env(
    resource: &ResourceDef,
    effects: &[PolicyEffect],
    env: &TemplateEnv<'_>,
) -> Result<Filter> {
    if env.actor.is_some_and(Actor::is_system) {
        return Ok(Filter::true_());
    }

    let mut acc = Filter::false_();
    for effect in effects.iter().rev() {
        acc = match effect {
            PolicyEffect::AuthorizeIf(check) => match check_outcome(resource, check, env)? {
                CheckOutcome::Filter(f) => Filter::or([f, acc]),
                CheckOutcome::Unsupported => acc,
            },
            PolicyEffect::AuthorizeUnless(check) => match check_outcome(resource, check, env)? {
                CheckOutcome::Filter(f) => Filter::or([negate_check_filter(f), acc]),
                CheckOutcome::Unsupported => acc,
            },
            PolicyEffect::ForbidIf(check) => match check_outcome(resource, check, env)? {
                CheckOutcome::Filter(f) => Filter::and([negate_check_filter(f), acc]),
                CheckOutcome::Unsupported => Filter::false_(),
            },
            PolicyEffect::ForbidUnless(check) => match check_outcome(resource, check, env)? {
                CheckOutcome::Filter(f) => Filter::and([f, acc]),
                CheckOutcome::Unsupported => Filter::false_(),
            },
        };
    }

    Ok(acc)
}

/// Whether a check holds for `actor` on `record`: true, false, or unknown where the
/// check can't be evaluated and the policy must fail closed.
enum CheckEval {
    True,
    False,
    Unsupported,
}

#[cfg(test)]
pub fn eval_policy_effects(
    resource: &ResourceDef,
    effects: &[PolicyEffect],
    actor: Option<&Actor>,
    record: Option<&FieldMap>,
) -> Result<bool> {
    let env = TemplateEnv::empty().with_actor(actor);
    eval_policy_effects_with_env(resource, effects, &env, record)
}

pub fn eval_policy_effects_with_env(
    resource: &ResourceDef,
    effects: &[PolicyEffect],
    env: &TemplateEnv<'_>,
    record: Option<&FieldMap>,
) -> Result<bool> {
    if env.actor.is_some_and(Actor::is_system) {
        return Ok(true);
    }

    for effect in effects {
        match effect {
            PolicyEffect::AuthorizeIf(check) => match eval_check(resource, check, env, record)? {
                CheckEval::True => return Ok(true),
                CheckEval::False | CheckEval::Unsupported => {}
            },
            PolicyEffect::AuthorizeUnless(check) => {
                match eval_check(resource, check, env, record)? {
                    CheckEval::False => return Ok(true),
                    CheckEval::True | CheckEval::Unsupported => {}
                }
            }
            PolicyEffect::ForbidIf(check) => match eval_check(resource, check, env, record)? {
                // Unknown fails closed: a deny check it can't evaluate denies.
                CheckEval::True | CheckEval::Unsupported => return Ok(false),
                CheckEval::False => {}
            },
            PolicyEffect::ForbidUnless(check) => match eval_check(resource, check, env, record)? {
                CheckEval::True => {}
                CheckEval::False | CheckEval::Unsupported => return Ok(false),
            },
        }
    }

    Ok(false)
}

fn eval_policy(
    resource: &ResourceDef,
    policy: &PolicyDef,
    env: &TemplateEnv<'_>,
    record: Option<&FieldMap>,
) -> Result<bool> {
    eval_policy_effects_with_env(resource, policy.checks, env, record)
}

impl Check {
    /// The record's fields this check reads.
    pub fn fields(&self, out: &mut Vec<String>) {
        match self {
            Check::RelatesToActor { field } => out.push((*field).to_string()),
            Check::Expr(src) => out.extend(src.get().local_fields.iter().cloned()),
            Check::And(checks) | Check::Or(checks) => {
                checks.iter().for_each(|check| check.fields(out))
            }
            Check::Always | Check::ActorPresent | Check::ActorAttributeEquals { .. } => {}
        }
    }
}

/// The record's fields `resource`'s field policies check: a read whose records are
/// redacted reads them, whatever it selects.
pub fn field_policy_fields(resource: &ResourceDef) -> Vec<&'static str> {
    let mut names = Vec::new();
    for policy in resource.field_policies {
        for effect in policy.checks {
            let (PolicyEffect::AuthorizeIf(check)
            | PolicyEffect::AuthorizeUnless(check)
            | PolicyEffect::ForbidIf(check)
            | PolicyEffect::ForbidUnless(check)) = effect;
            check.fields(&mut names);
        }
    }
    let mut out = Vec::new();
    for name in names {
        if let Some(attr) = resource.attribute(&name) {
            out.push(attr.name);
        } else if let Some(calc) = resource.calculation(&name) {
            out.push(calc.name);
        } else if let Some(agg) = resource.aggregate(&name) {
            out.push(agg.name);
        }
    }
    out
}

pub fn redact_fields(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    fields: &mut FieldMap,
) -> Result<()> {
    let env = TemplateEnv::empty().with_actor(actor);
    redact_fields_with_env(resource, &env, fields)
}

pub fn redact_fields_with_env(
    resource: &ResourceDef,
    env: &TemplateEnv<'_>,
    fields: &mut FieldMap,
) -> Result<()> {
    // Every policy checks the record as it was read, then the fields they hide go: one
    // hidden first mustn't read as nil to a policy checking it after.
    for field in hidden_fields_with_env(resource, env, fields)? {
        fields.insert(field.to_string(), Value::Null);
    }
    Ok(())
}

/// The fields of `record` that `actor` may not see under `resource`'s field policies,
/// including inherited calculation visibility, checked against the intact record.
pub fn hidden_fields(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    record: &FieldMap,
) -> Result<Vec<&'static str>> {
    let env = TemplateEnv::empty().with_actor(actor);
    hidden_fields_with_env(resource, &env, record)
}

pub fn hidden_fields_with_env(
    resource: &ResourceDef,
    env: &TemplateEnv<'_>,
    record: &FieldMap,
) -> Result<Vec<&'static str>> {
    if env.actor.is_some_and(Actor::is_system) {
        return Ok(Vec::new());
    }
    let mut hidden: Vec<_> = resource
        .attributes
        .iter()
        .filter(|attr| resource.sensitive_attribute(attr.name))
        .map(|attr| attr.name)
        .collect();
    for fp in resource.field_policies {
        if !eval_policy_effects_with_env(resource, fp.checks, env, Some(record))? {
            hidden.push(fp.field);
        }
    }
    for calc in resource.calculations {
        if record.contains_key(calc.name)
            && !crate::derived::calculation_visible_with_env(resource, env, record, calc.name)?
        {
            hidden.push(calc.name);
        }
    }
    Ok(hidden)
}

/// Where `actor` may read every one of `fields` of `resource` under its field policies, as
/// a filter on the record: `None` where nothing hides any of them.
pub(crate) fn readable_condition(
    resource: &ResourceDef,
    fields: &[&str],
    env: &TemplateEnv<'_>,
) -> Result<Option<Filter>> {
    let conditions: Vec<Filter> = fields
        .iter()
        .map(|field| field_read_condition_with_env(resource, field, env))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    let combined = Filter::and(conditions);
    if combined.is_true() {
        Ok(None)
    } else {
        Ok(Some(combined))
    }
}

/// Where `actor` may read `field` of `resource` under its field policies, as a filter on
/// the record, including calculation dependencies unless declassified. `None` means
/// unrestricted visibility. Primary keys remain readable.
pub fn field_read_condition(
    resource: &ResourceDef,
    field: &str,
    actor: Option<&Actor>,
) -> Result<Option<Filter>> {
    let env = TemplateEnv::empty().with_actor(actor);
    field_read_condition_with_env(resource, field, &env)
}

pub fn field_read_condition_with_env(
    resource: &ResourceDef,
    field: &str,
    env: &TemplateEnv<'_>,
) -> Result<Option<Filter>> {
    if resource.sensitive_attribute(field) && !env.actor.is_some_and(Actor::is_system) {
        return Ok(Some(Filter::false_()));
    }

    if env.actor.is_some_and(Actor::is_system) {
        return Ok(None);
    }
    if resource.primary_key().is_some_and(|pk| pk.name == field) {
        return Ok(None);
    }
    field_condition_inner(resource, field, env, &mut Vec::new())
}

fn field_condition_inner(
    resource: &ResourceDef,
    field: &str,
    env: &TemplateEnv<'_>,
    visiting: &mut Vec<String>,
) -> Result<Option<Filter>> {
    if resource.sensitive_attribute(field) && !env.actor.is_some_and(Actor::is_system) {
        return Ok(Some(Filter::false_()));
    }
    if visiting.iter().any(|name| name == field) || visiting.len() >= 64 {
        return Err(Error::Invalid(format!(
            "cyclic calculation dependencies at `{field}`"
        )));
    }
    visiting.push(field.to_string());
    let mut conditions = resource
        .field_policies
        .iter()
        .filter(|policy| policy.field == field)
        .map(|policy| effects_to_filter_with_env(resource, policy.checks, env))
        .collect::<Result<Vec<_>>>()?;
    if let Some(calc) = resource.calculation(field) {
        let dependencies = calc.validate_dependencies(resource)?;
        if !calc.declassify {
            for dependency in dependencies {
                conditions.extend(field_condition_inner(resource, &dependency, env, visiting)?);
            }
        }
    }
    visiting.pop();
    let combined = Filter::and(conditions);
    if combined.is_true() {
        Ok(None)
    } else {
        Ok(Some(combined))
    }
}

/// A client's filter on `resource`, as `actor` may run it: a field a field policy hides
/// reads as null where it's hidden, as Ash reads a client's reference to it (`if <policy>
/// then field else nil`). A filter can't find records by values the actor can't see.
pub fn guard_input_filter(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    filter: Filter,
) -> Result<Filter> {
    crate::plan_filter(
        resource,
        actor,
        None,
        crate::TrustedExpr::Filter(crate::ClientExpr::new(filter).into_filter()),
    )
}

/// Guards a client-supplied [`Expr`] against field policies, sensitive fields, and
/// forbidden trusted nodes (§5).
pub(crate) fn guard_client_expr(
    resource: &ResourceDef,
    env: &TemplateEnv<'_>,
    expr: Expr,
    positive: bool,
) -> Result<Expr> {
    match expr {
        Expr::Fragment(_) | Expr::Template(_) => Err(Error::Invalid(
            "client expressions cannot contain trusted data-layer, template, or keyset nodes"
                .into(),
        )),
        Expr::Plan(node) => match *node {
            PlanNode::Keyset(_) | PlanNode::Traversal(_) => Err(Error::Invalid(
                "client expressions cannot contain trusted data-layer or keyset nodes".into(),
            )),
            PlanNode::Client(input) => guard_client_expr(resource, env, input.0, positive),
            PlanNode::Projected(p) => Ok(Expr::Plan(Box::new(PlanNode::Projected(p)))),
        },
        Expr::Lit(Value::Bool(b)) => Ok(Expr::Lit(Value::Bool(b))),
        Expr::And(parts) => Ok(Expr::and(
            parts
                .into_iter()
                .map(|part| guard_client_expr(resource, env, part, positive))
                .collect::<Result<Vec<_>>>()?,
        )),
        Expr::Or(parts) => Ok(Expr::or(
            parts
                .into_iter()
                .map(|part| guard_client_expr(resource, env, part, positive))
                .collect::<Result<Vec<_>>>()?,
        )),
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } => Ok(!guard_client_expr(resource, env, *expr, !positive)?),
        Expr::Exists { path, predicate } => {
            if path.len() == 1
                && let Some(rel) = resource.relationship(&path[0])
            {
                let dest = (rel.destination)();
                let inner = guard_client_expr(dest, env, *predicate, true)?;
                Ok(Expr::Exists {
                    path,
                    predicate: Box::new(inner),
                })
            } else {
                Ok(Expr::Exists { path, predicate })
            }
        }
        // Empty `IN` is always false regardless of field visibility, but `left` must still
        // be checked for sensitive fields, trusted fragments, templates, and planner nodes.
        Expr::Binary {
            op: BinaryOp::In,
            left,
            ref right,
        } if matches!(right.as_ref(), Expr::Lit(Value::Array(vals)) if vals.is_empty()) => {
            guard_client_value_expr(resource, env, *left)?;
            Ok(Expr::false_())
        }
        // Algebraic simplification for simple single-field `is_nil(field)` predicates.
        Expr::Unary {
            op: UnaryOp::IsNil,
            expr: inner,
        } if matches!(inner.as_ref(), Expr::Ref(r) if r.path.is_empty()) => {
            let Expr::Ref(r) = *inner else { unreachable!() };
            check_client_field_public(resource, &r.field)?;
            let cond = field_read_condition_with_env(resource, &r.field, env)?;
            let field_name = r.field.clone();
            let leaf = maybe_project_leaf(
                resource,
                &field_name,
                Expr::Unary {
                    op: UnaryOp::IsNil,
                    expr: Box::new(Expr::Ref(r)),
                },
            );
            Ok(match cond {
                None => leaf,
                Some(c) => Expr::or([negate_check_expr(c.into_expr()), leaf]),
            })
        }
        // Algebraic simplification for simple single-field comparisons (`field op lit`).
        Expr::Binary {
            op:
                op @ (BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Lte
                | BinaryOp::Gt
                | BinaryOp::Gte
                | BinaryOp::In
                | BinaryOp::Has),
            left,
            right,
        } if matches!(left.as_ref(), Expr::Ref(r) if r.path.is_empty())
            && matches!(right.as_ref(), Expr::Lit(_)) =>
        {
            let Expr::Ref(r) = *left else { unreachable!() };
            check_client_field_public(resource, &r.field)?;
            let cond = field_read_condition_with_env(resource, &r.field, env)?;
            let field_name = r.field.clone();
            let leaf = maybe_project_leaf(
                resource,
                &field_name,
                Expr::Binary {
                    op,
                    left: Box::new(Expr::Ref(r)),
                    right,
                },
            );
            Ok(apply_polarity_guard(cond, leaf, positive))
        }
        // Algebraic simplification for simple single-field text matches (`contains(field, lit)`).
        Expr::Call {
            func:
                func @ (BuiltinFn::Contains
                | BuiltinFn::StartsWith
                | BuiltinFn::EndsWith
                | BuiltinFn::Like
                | BuiltinFn::ILike),
            args,
        } if args.len() == 2
            && matches!(&args[0], Expr::Ref(r) if r.path.is_empty())
            && matches!(&args[1], Expr::Lit(_)) =>
        {
            let field_name = match &args[0] {
                Expr::Ref(r) => r.field.clone(),
                _ => unreachable!(),
            };
            check_client_field_public(resource, &field_name)?;
            let cond = field_read_condition_with_env(resource, &field_name, env)?;
            let leaf = maybe_project_leaf(resource, &field_name, Expr::Call { func, args });
            Ok(apply_polarity_guard(cond, leaf, positive))
        }
        // General arbitrary client expression: guard every `Expr::Ref` with
        // `if <field_policy> then <ref> else null`.
        other => guard_client_value_expr(resource, env, other),
    }
}

fn check_client_field_public(resource: &ResourceDef, field: &str) -> Result<()> {
    if !resource.is_public_field(field) {
        return Err(Error::Invalid(format!(
            "field `{field}` on {} is not public",
            resource.name
        )));
    }
    Ok(())
}

fn maybe_project_leaf(resource: &ResourceDef, field: &str, leaf: Expr) -> Expr {
    if resource.calculation(field).is_some() || resource.aggregate(field).is_some() {
        Expr::Plan(Box::new(PlanNode::Projected(ProjectedExpr::new(leaf))))
    } else {
        leaf
    }
}

fn apply_polarity_guard(cond: Option<Filter>, leaf: Expr, positive: bool) -> Expr {
    match cond {
        None => leaf,
        // Negated, `not (c and leaf)` would hold where it's hidden: `negate_check_expr(c) or leaf`
        // negates to `not_nil_true(c) and not leaf`, failing closed when `c` is SQL NULL.
        Some(c) if positive => Expr::and([c.into_expr(), leaf]),
        Some(c) => Expr::or([negate_check_expr(c.into_expr()), leaf]),
    }
}

fn guard_client_value_expr(
    resource: &ResourceDef,
    env: &TemplateEnv<'_>,
    expr: Expr,
) -> Result<Expr> {
    Ok(match expr {
        Expr::Fragment(_) | Expr::Template(_) => {
            return Err(Error::Invalid(
                "client expressions cannot contain trusted data-layer, template, or keyset nodes"
                    .into(),
            ));
        }
        Expr::Plan(node) => match *node {
            PlanNode::Keyset(_) | PlanNode::Traversal(_) => {
                return Err(Error::Invalid(
                    "client expressions cannot contain trusted data-layer or keyset nodes".into(),
                ));
            }
            PlanNode::Client(input) => guard_client_value_expr(resource, env, input.0)?,
            PlanNode::Projected(p) => Expr::Plan(Box::new(PlanNode::Projected(p))),
        },
        Expr::Ref(r) if r.path.is_empty() => {
            check_client_field_public(resource, &r.field)?;
            let cond = field_read_condition_with_env(resource, &r.field, env)?;
            let field_name = r.field.clone();
            let inner = maybe_project_leaf(resource, &field_name, Expr::Ref(r));
            match cond {
                None => inner,
                Some(c) if c.is_false() => {
                    match crate::expr::typecheck::field_type(resource, &field_name) {
                        Some(ty) => Expr::cast(Expr::null(), ty),
                        None => Expr::null(),
                    }
                }
                Some(c) => Expr::if_else(c.into_expr(), inner, Expr::null()),
            }
        }
        Expr::Ref(r) => Expr::Ref(r),
        Expr::Lit(v) => Expr::Lit(v),
        Expr::Unary { op, expr } => Expr::Unary {
            op,
            expr: Box::new(guard_client_value_expr(resource, env, *expr)?),
        },
        Expr::Binary { op, left, right } => Expr::Binary {
            op,
            left: Box::new(guard_client_value_expr(resource, env, *left)?),
            right: Box::new(guard_client_value_expr(resource, env, *right)?),
        },
        Expr::And(parts) => Expr::And(
            parts
                .into_iter()
                .map(|p| guard_client_value_expr(resource, env, p))
                .collect::<Result<Vec<_>>>()?,
        ),
        Expr::Or(parts) => Expr::Or(
            parts
                .into_iter()
                .map(|p| guard_client_value_expr(resource, env, p))
                .collect::<Result<Vec<_>>>()?,
        ),
        Expr::Call { func, args } => Expr::Call {
            func,
            args: args
                .into_iter()
                .map(|a| guard_client_value_expr(resource, env, a))
                .collect::<Result<Vec<_>>>()?,
        },
        Expr::If {
            cond,
            then_expr,
            else_expr,
        } => Expr::If {
            cond: Box::new(guard_client_value_expr(resource, env, *cond)?),
            then_expr: Box::new(guard_client_value_expr(resource, env, *then_expr)?),
            else_expr: Box::new(guard_client_value_expr(resource, env, *else_expr)?),
        },
        Expr::Cast { expr, ty } => Expr::Cast {
            expr: Box::new(guard_client_value_expr(resource, env, *expr)?),
            ty,
        },
        Expr::Exists { path, predicate } => {
            if path.len() == 1
                && let Some(rel) = resource.relationship(&path[0])
            {
                let dest = (rel.destination)();
                let inner = guard_client_expr(dest, env, *predicate, true)?;
                Expr::Exists {
                    path,
                    predicate: Box::new(inner),
                }
            } else {
                Expr::Exists { path, predicate }
            }
        }
        Expr::Parent(inner) => Expr::Parent(inner),
    })
}

/// A client's sort on `resource`, as `actor` may run it: a field a field policy hides
/// sorts as null where it's hidden, as Ash sorts by a client's reference to it.
pub fn guard_input_sort(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    sorts: Vec<Sort>,
) -> Result<Vec<Sort>> {
    let env = TemplateEnv::empty().with_actor(actor);
    guard_input_sort_with_env(resource, &env, sorts)
}

pub fn guard_input_sort_with_env(
    resource: &ResourceDef,
    env: &TemplateEnv<'_>,
    sorts: Vec<Sort>,
) -> Result<Vec<Sort>> {
    sorts
        .into_iter()
        .map(|sort| {
            let guard = field_read_condition_with_env(resource, &sort.field, env)?;
            Ok(Sort {
                guard,
                projected: true,
                ..sort
            })
        })
        .collect()
}

/// The records `actor` may run the write `action` on, as a filter: what [`authorize_write`]
/// decides record by record, as Ash compiles a write's policies into an atomic update.
#[cfg(test)]
pub fn write_filter(
    resource: &ResourceDef,
    action: &ActionDef,
    actor: Option<&Actor>,
) -> Result<Filter> {
    let env = TemplateEnv::empty().with_actor(actor);
    write_filter_with_env(resource, action, &env)
}

pub fn write_filter_with_env(
    resource: &ResourceDef,
    action: &ActionDef,
    env: &TemplateEnv<'_>,
) -> Result<Filter> {
    if env.actor.is_some_and(Actor::is_system) || resource.policies.is_empty() {
        return Ok(Filter::true_());
    }
    let applicable: Vec<_> = resource
        .policies
        .iter()
        .filter(|policy| policy.applies(action))
        .collect();
    if applicable.is_empty() {
        return Ok(Filter::false_());
    }
    combine_policy_filters(resource, &applicable, env)
}

/// `check` as a filter on `resource`'s records, for `actor`. A check that can't be
/// evaluated compiles to false; policy effects that must fail closed treat it as
/// unknown instead.
pub fn check_to_filter(
    resource: &ResourceDef,
    check: &Check,
    actor: Option<&Actor>,
) -> Result<Filter> {
    let env = TemplateEnv::empty().with_actor(actor);
    check_to_filter_with_env(resource, check, &env)
}

pub fn check_to_filter_with_env(
    resource: &ResourceDef,
    check: &Check,
    env: &TemplateEnv<'_>,
) -> Result<Filter> {
    Ok(match check_outcome(resource, check, env)? {
        CheckOutcome::Filter(filter) => filter,
        CheckOutcome::Unsupported => Filter::false_(),
    })
}

fn is_row_independent(expr: &Expr) -> bool {
    match expr {
        Expr::Lit(_) => true,
        Expr::Ref(_)
        | Expr::Exists { .. }
        | Expr::Parent(_)
        | Expr::Fragment(_)
        | Expr::Plan(_) => false,
        Expr::Template(_) => false,
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => is_row_independent(expr),
        Expr::Binary { left, right, .. } => is_row_independent(left) && is_row_independent(right),
        Expr::And(parts) | Expr::Or(parts) | Expr::Call { args: parts, .. } => {
            parts.iter().all(is_row_independent)
        }
        Expr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            is_row_independent(cond)
                && is_row_independent(then_expr)
                && is_row_independent(else_expr)
        }
    }
}

fn expr_check_outcome(
    resource: &ResourceDef,
    source: ExprSource,
    env: &TemplateEnv<'_>,
) -> CheckOutcome {
    let (resolved, report) = match source.resolve_with_report(env) {
        Ok(res) => res,
        Err(_) => return CheckOutcome::Unsupported,
    };
    // Missing actor when `^actor(...)` was referenced: short-circuit to false (PR #100).
    if report.missing_actor {
        return CheckOutcome::Filter(Filter::false_());
    }
    if bind_filled_and_type(
        &resolved,
        resource,
        TrustLevel::Trusted,
        Some(AttrType::Boolean),
    )
    .is_err()
    {
        return CheckOutcome::Unsupported;
    }
    if is_row_independent(&resolved) {
        let empty = FieldMap::new();
        return match eval_expr(&resolved, &EvalContext::record(resource, &empty)) {
            Ok(Value::Bool(true)) => CheckOutcome::Filter(Filter::true_()),
            Ok(Value::Bool(false) | Value::Null) => CheckOutcome::Filter(Filter::false_()),
            _ => CheckOutcome::Unsupported,
        };
    }
    CheckOutcome::Filter(Filter::from_expr(resolved.into_owned()))
}

/// `check` as a filter, or [`CheckOutcome::Unsupported`] where the check can't be evaluated.
fn check_outcome(
    resource: &ResourceDef,
    check: &Check,
    env: &TemplateEnv<'_>,
) -> Result<CheckOutcome> {
    let actor = env.actor;
    Ok(match check {
        Check::Always => CheckOutcome::Filter(Filter::true_()),
        Check::ActorPresent => CheckOutcome::Filter(if actor.is_some() {
            Filter::true_()
        } else {
            Filter::false_()
        }),
        Check::RelatesToActor { field } => relates_to_actor(resource, field, actor),
        Check::ActorAttributeEquals { attr, value } => {
            CheckOutcome::Filter(if actor.is_some_and(|actor| actor.attr_eq(attr, *value)) {
                Filter::true_()
            } else {
                Filter::false_()
            })
        }
        Check::Expr(source) => expr_check_outcome(resource, *source, env),
        Check::And(checks) => {
            let mut parts = Vec::new();
            let mut unsupported = false;
            for check in *checks {
                match check_outcome(resource, check, env)? {
                    // One false part is false however unknown the rest are.
                    CheckOutcome::Filter(f) if f.is_false() => {
                        return Ok(CheckOutcome::Filter(Filter::false_()));
                    }
                    CheckOutcome::Filter(filter) => parts.push(filter),
                    CheckOutcome::Unsupported => unsupported = true,
                }
            }
            if unsupported {
                CheckOutcome::Unsupported
            } else {
                CheckOutcome::Filter(Filter::and(parts))
            }
        }
        Check::Or(checks) => {
            let mut parts = Vec::new();
            let mut unsupported = false;
            for check in *checks {
                match check_outcome(resource, check, env)? {
                    // One true part is true however unknown the rest are.
                    CheckOutcome::Filter(f) if f.is_true() => {
                        return Ok(CheckOutcome::Filter(Filter::true_()));
                    }
                    CheckOutcome::Filter(filter) => parts.push(filter),
                    CheckOutcome::Unsupported => unsupported = true,
                }
            }
            if unsupported {
                CheckOutcome::Unsupported
            } else {
                CheckOutcome::Filter(Filter::or(parts))
            }
        }
    })
}

/// `relates_to_actor(field)` for `actor`: an equality filter where the field can hold the
/// actor's key, false where it definitely can't, and unsupported where the field's type
/// isn't a key type or the field names no typed attribute.
fn relates_to_actor(resource: &ResourceDef, field: &str, actor: Option<&Actor>) -> CheckOutcome {
    let Some(actor) = actor else {
        return CheckOutcome::Filter(Filter::false_());
    };
    // An actor built from a record of another resource is not the principal a field
    // relates to, however equal their keys are.
    if let (Some(actual), Some(expected)) = (actor.resource(), resource.actor_resource_for(field))
        && actual != expected
    {
        return CheckOutcome::Filter(Filter::false_());
    }
    match crate::input::field_type(resource, field) {
        Some(ty) if ActorId::supports_key_type(ty) => match actor.id.value_for(ty) {
            Some(id) => CheckOutcome::Filter(Filter::eq(field, id)),
            None => CheckOutcome::Filter(Filter::false_()),
        },
        // A case-insensitive, date-like or otherwise string-backed field never holds an
        // actor's key, and a field with no attribute type can't be compared either.
        _ => CheckOutcome::Unsupported,
    }
}

fn eval_check(
    resource: &ResourceDef,
    check: &Check,
    env: &TemplateEnv<'_>,
    record: Option<&FieldMap>,
) -> Result<CheckEval> {
    Ok(match check_outcome(resource, check, env)? {
        CheckOutcome::Unsupported => CheckEval::Unsupported,
        CheckOutcome::Filter(filter) => {
            let holds = match record {
                Some(record) => {
                    eval_expr(filter.as_expr(), &EvalContext::record(resource, record)).ok()
                        == Some(Value::Bool(true))
                }
                None => filter.is_true(),
            };
            if holds {
                CheckEval::True
            } else {
                CheckEval::False
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::action::ActionDef;
    use crate::fields;
    use crate::resource::{AttrType, AttributeDef, DataLayerKind, ResourceDef};

    const fn eq_true(f: fn() -> Expr) -> Check {
        Check::Expr(ExprSource::dynamic(f))
    }

    fn flag_a_true() -> Expr {
        Expr::field("flag_a").eq(Expr::true_())
    }
    fn flag_b_true() -> Expr {
        Expr::field("flag_b").eq(Expr::true_())
    }
    fn flag_c_true() -> Expr {
        Expr::field("flag_c").eq(Expr::true_())
    }
    fn rep_is_nil() -> Expr {
        Expr::field("representative_id").is_nil()
    }

    const THING: ResourceDef = ResourceDef {
        name: "Thing",
        table: "things",
        attributes: &[
            AttributeDef::uuid_pk("id"),
            AttributeDef::required("owner_id", AttrType::Uuid),
        ],
        relationships: &[],
        actions: &[ActionDef::read("read").primary()],
        policies: &[PolicyDef::when(
            PolicyWhen::ActionType(ActionKind::Read),
            &[PolicyEffect::AuthorizeIf(Check::RelatesToActor {
                field: "owner_id",
            })],
        )],
        field_policies: &[],
        calculations: &[],
        aggregates: &[],
        extensions: &[],
        notifiers: &[],
        identities: &[],
        indexes: &[],
        checks: &[],
        statements: &[],
        embedded: false,
        data_layer: DataLayerKind::Memory,
        timestamps: None,
        store_type_id: crate::store::default_store_type_id,
        store_name: "DefaultStore",
        multitenancy: None,
    };

    const QUEUE: ResourceDef = ResourceDef {
        name: "Ticket",
        table: "tickets",
        attributes: &[AttributeDef::optional("representative_id", AttrType::Uuid)],
        relationships: &[],
        actions: &[ActionDef::read("read").primary()],
        policies: &[PolicyDef::when(
            PolicyWhen::ActionType(ActionKind::Read),
            &[PolicyEffect::AuthorizeIf(Check::And(&[
                Check::Expr(ExprSource::dynamic(rep_is_nil)),
                Check::ActorAttributeEquals {
                    attr: "role",
                    value: ConstValue::Str("representative"),
                },
            ]))],
        )],
        field_policies: &[],
        calculations: &[],
        aggregates: &[],
        extensions: &[],
        notifiers: &[],
        identities: &[],
        indexes: &[],
        checks: &[],
        statements: &[],
        embedded: false,
        data_layer: DataLayerKind::Memory,
        timestamps: None,
        store_type_id: crate::store::default_store_type_id,
        store_name: "DefaultStore",
        multitenancy: None,
    };

    #[test]
    fn read_filter_keeps_rows_related_to_actor() {
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        let actor = Actor::new(owner);
        let filter = compile_read_filter(&THING, &THING.actions[0], Some(&actor))
            .unwrap()
            .unwrap();

        assert!(filter.matches(&fields! { "owner_id" => owner }));
        assert!(!filter.matches(&fields! { "owner_id" => other }));
    }

    #[test]
    fn actor_with_another_key_type_is_forbidden() {
        for actor in [Actor::new(7_i64), Actor::new(Uuid::new_v4().to_string())] {
            let err = compile_read_filter(&THING, &THING.actions[0], Some(&actor)).unwrap_err();
            assert!(matches!(err, Error::Forbidden));
        }
    }

    #[test]
    fn missing_actor_is_forbidden_where_a_policy_relates_to_actor() {
        let err = compile_read_filter(&THING, &THING.actions[0], None).unwrap_err();
        assert!(matches!(err, Error::Forbidden));
    }

    #[test]
    fn an_actor_no_policy_lets_read_is_forbidden() {
        // QUEUE lets only a representative read; a customer settles to false before any row.
        let customer = Actor::new(Uuid::new_v4()).with("role", "customer");
        let err = compile_read_filter(&QUEUE, &QUEUE.actions[0], Some(&customer)).unwrap_err();
        assert!(matches!(err, Error::Forbidden));
    }

    #[test]
    fn actor_attribute_and_nil_compile_to_record_filter() {
        let rep = Actor::new(Uuid::new_v4()).with("role", "representative");
        let customer = Actor::new(Uuid::new_v4()).with("role", "customer");
        let unassigned = fields! { "representative_id" => Option::<Uuid>::None };
        let assigned = fields! { "representative_id" => Uuid::new_v4() };

        let as_rep = compile_read_filter(&QUEUE, &QUEUE.actions[0], Some(&rep))
            .unwrap()
            .unwrap();

        assert!(as_rep.matches(&unassigned));
        assert!(!as_rep.matches(&assigned));
        assert!(compile_read_filter(&QUEUE, &QUEUE.actions[0], Some(&customer)).is_err());
    }

    const SEMANTICS_ATTRS: &[AttributeDef] = &[
        AttributeDef::uuid_pk("id"),
        AttributeDef::required("owner_id", AttrType::Uuid),
        AttributeDef::optional("flag_a", AttrType::Boolean),
        AttributeDef::optional("flag_b", AttrType::Boolean),
        AttributeDef::optional("flag_c", AttrType::Boolean),
        AttributeDef::optional("ci_owner", AttrType::CiString),
        AttributeDef::optional("secret", AttrType::String),
    ];

    const SEMANTICS_ACTIONS: &[ActionDef] = &[
        ActionDef::read("read").primary(),
        ActionDef::update("update").primary(),
    ];

    fn semantics_resource(
        policies: &'static [PolicyDef],
        field_policies: &'static [FieldPolicyDef],
    ) -> ResourceDef {
        ResourceDef {
            name: "Item",
            table: "items",
            attributes: SEMANTICS_ATTRS,
            relationships: &[],
            actions: SEMANTICS_ACTIONS,
            policies,
            field_policies,
            calculations: &[],
            aggregates: &[],
            extensions: &[],
            notifiers: &[],
            identities: &[],
            indexes: &[],
            checks: &[],
            statements: &[],
            embedded: false,
            data_layer: DataLayerKind::Memory,
            timestamps: None,
            store_type_id: crate::store::default_store_type_id,
            store_name: "DefaultStore",
            multitenancy: None,
        }
    }

    fn assert_effects_agree(
        resource: &ResourceDef,
        effects: &[PolicyEffect],
        actor: Option<&Actor>,
        record: &FieldMap,
        expected: bool,
    ) {
        let eval = eval_policy_effects(resource, effects, actor, Some(record)).unwrap();
        let filter = effects_to_filter(resource, effects, actor).unwrap();
        let matched = filter.matches(record);
        assert_eq!(
            eval, expected,
            "eval_policy_effects mismatch for record {record:?}"
        );
        assert_eq!(
            matched, expected,
            "effects_to_filter mismatch for record {record:?}, filter={filter:?}"
        );
    }

    fn assert_policies_agree(
        resource: &ResourceDef,
        actor: Option<&Actor>,
        record: &FieldMap,
        expected: bool,
    ) {
        let read_action = &resource.actions[0];
        let write_action = &resource.actions[1];

        let read_filter = compile_read_filter(resource, read_action, actor).unwrap();
        let read_allowed = read_filter.as_ref().is_none_or(|f| f.matches(record));
        let write_f = write_filter(resource, write_action, actor).unwrap();
        let write_f_allowed = write_f.matches(record);
        let write_eval = authorize_write(resource, write_action, actor, Some(record)).is_ok();

        assert_eq!(
            read_allowed, expected,
            "compile_read_filter mismatch for record {record:?}, filter={read_filter:?}"
        );
        assert_eq!(
            write_f_allowed, expected,
            "write_filter mismatch for record {record:?}, filter={write_f:?}"
        );
        assert_eq!(
            write_eval, expected,
            "authorize_write mismatch for record {record:?}"
        );
    }

    #[test]
    fn empty_and_forbid_only_policies_deny() {
        let resource = semantics_resource(&[], &[]);
        let actor = Actor::new(Uuid::new_v4());
        let open = fields! { "flag_a" => false };
        let blocked = fields! { "flag_a" => true };
        let null_flag = fields! { "flag_a" => Value::Null };

        // No clauses -> default deny.
        assert_eq!(
            effects_to_filter(&resource, &[], Some(&actor)).unwrap(),
            Filter::false_()
        );
        assert_effects_agree(&resource, &[], Some(&actor), &open, false);

        // forbid_if alone -> denies even when check is false or null.
        let forbid_if_only = [PolicyEffect::ForbidIf(eq_true(flag_a_true))];
        assert_eq!(
            effects_to_filter(&resource, &forbid_if_only, Some(&actor)).unwrap(),
            Filter::false_()
        );
        for rec in [&open, &blocked, &null_flag] {
            assert_effects_agree(&resource, &forbid_if_only, Some(&actor), rec, false);
        }

        // forbid_unless alone -> denies even when check is true.
        let forbid_unless_only = [PolicyEffect::ForbidUnless(Check::ActorPresent)];
        assert_eq!(
            effects_to_filter(&resource, &forbid_unless_only, Some(&actor)).unwrap(),
            Filter::false_()
        );
        assert_effects_agree(&resource, &forbid_unless_only, Some(&actor), &open, false);
    }

    #[test]
    fn clause_order_first_deciding_clause_wins() {
        let resource = semantics_resource(&[], &[]);
        let actor = Actor::new(Uuid::new_v4());
        let check_a = eq_true(flag_a_true);
        let check_b = eq_true(flag_b_true);
        let check_c = eq_true(flag_c_true);

        let auth_then_forbid = [
            PolicyEffect::AuthorizeIf(check_a),
            PolicyEffect::ForbidIf(check_b),
        ];
        let forbid_then_auth = [
            PolicyEffect::ForbidIf(check_b),
            PolicyEffect::AuthorizeIf(check_a),
        ];
        let three_clause = [
            PolicyEffect::AuthorizeIf(check_a),
            PolicyEffect::ForbidIf(check_b),
            PolicyEffect::AuthorizeIf(check_c),
        ];

        let vals = [Value::Bool(true), Value::Bool(false), Value::Null];
        for a in &vals {
            for b in &vals {
                let rec = fields! { "flag_a" => a.clone(), "flag_b" => b.clone() };
                let a_holds = *a == Value::Bool(true);
                let b_holds = *b == Value::Bool(true);

                assert_effects_agree(&resource, &auth_then_forbid, Some(&actor), &rec, a_holds);
                assert_effects_agree(
                    &resource,
                    &forbid_then_auth,
                    Some(&actor),
                    &rec,
                    !b_holds && a_holds,
                );

                for c in &vals {
                    let rec3 = fields! {
                        "flag_a" => a.clone(),
                        "flag_b" => b.clone(),
                        "flag_c" => c.clone(),
                    };
                    let c_holds = *c == Value::Bool(true);
                    let expected = a_holds || (!b_holds && c_holds);
                    assert_effects_agree(&resource, &three_clause, Some(&actor), &rec3, expected);
                }
            }
        }
    }

    #[test]
    fn unless_forms_and_compound_checks_respect_order_and_nulls() {
        let resource = semantics_resource(&[], &[]);
        let actor = Actor::new(Uuid::new_v4());
        let check_a = eq_true(flag_a_true);
        let check_b = eq_true(flag_b_true);
        let check_c = eq_true(flag_c_true);

        let auth_unless_chain = [
            PolicyEffect::AuthorizeUnless(check_a),
            PolicyEffect::ForbidIf(check_b),
            PolicyEffect::AuthorizeIf(check_c),
        ];
        let forbid_unless_then_auth = [
            PolicyEffect::ForbidUnless(check_a),
            PolicyEffect::AuthorizeIf(check_b),
        ];
        let auth_then_forbid_unless = [
            PolicyEffect::AuthorizeIf(check_a),
            PolicyEffect::ForbidUnless(check_b),
            PolicyEffect::AuthorizeIf(check_c),
        ];
        let forbid_then_auth_unless = [
            PolicyEffect::ForbidIf(check_a),
            PolicyEffect::AuthorizeUnless(check_b),
        ];

        let vals = [Value::Bool(true), Value::Bool(false), Value::Null];
        for a in &vals {
            for b in &vals {
                let a_holds = *a == Value::Bool(true);
                let b_holds = *b == Value::Bool(true);
                let rec = fields! { "flag_a" => a.clone(), "flag_b" => b.clone() };

                assert_effects_agree(
                    &resource,
                    &forbid_unless_then_auth,
                    Some(&actor),
                    &rec,
                    a_holds && b_holds,
                );
                assert_effects_agree(
                    &resource,
                    &forbid_then_auth_unless,
                    Some(&actor),
                    &rec,
                    !a_holds && !b_holds,
                );

                for c in &vals {
                    let c_holds = *c == Value::Bool(true);
                    let rec3 = fields! {
                        "flag_a" => a.clone(),
                        "flag_b" => b.clone(),
                        "flag_c" => c.clone(),
                    };
                    assert_effects_agree(
                        &resource,
                        &auth_unless_chain,
                        Some(&actor),
                        &rec3,
                        !a_holds || (!b_holds && c_holds),
                    );
                    assert_effects_agree(
                        &resource,
                        &auth_then_forbid_unless,
                        Some(&actor),
                        &rec3,
                        a_holds || (b_holds && c_holds),
                    );
                }
            }
        }

        const AND_AB: &[Check] = &[eq_true(flag_a_true), eq_true(flag_b_true)];
        const OR_AB: &[Check] = &[eq_true(flag_a_true), eq_true(flag_b_true)];
        let forbid_and = [
            PolicyEffect::ForbidIf(Check::And(AND_AB)),
            PolicyEffect::AuthorizeIf(Check::Always),
        ];
        let auth_unless_or = [PolicyEffect::AuthorizeUnless(Check::Or(OR_AB))];
        for a in &vals {
            for b in &vals {
                let a_holds = *a == Value::Bool(true);
                let b_holds = *b == Value::Bool(true);
                let rec = fields! { "flag_a" => a.clone(), "flag_b" => b.clone() };
                assert_effects_agree(
                    &resource,
                    &forbid_and,
                    Some(&actor),
                    &rec,
                    !(a_holds && b_holds),
                );
                assert_effects_agree(
                    &resource,
                    &auth_unless_or,
                    Some(&actor),
                    &rec,
                    !(a_holds || b_holds),
                );
            }
        }
    }

    #[test]
    fn unsupported_check_fails_closed_in_each_clause_kind() {
        let resource = semantics_resource(&[], &[]);
        let actor = Actor::new("alice");
        let rec = fields! { "ci_owner" => "alice", "flag_a" => true };
        let unsupported = Check::RelatesToActor { field: "ci_owner" };

        assert_effects_agree(
            &resource,
            &[PolicyEffect::AuthorizeIf(unsupported)],
            Some(&actor),
            &rec,
            false,
        );
        assert_effects_agree(
            &resource,
            &[
                PolicyEffect::AuthorizeIf(unsupported),
                PolicyEffect::AuthorizeIf(Check::Always),
            ],
            Some(&actor),
            &rec,
            true,
        );

        assert_effects_agree(
            &resource,
            &[PolicyEffect::AuthorizeUnless(unsupported)],
            Some(&actor),
            &rec,
            false,
        );
        assert_effects_agree(
            &resource,
            &[
                PolicyEffect::AuthorizeUnless(unsupported),
                PolicyEffect::AuthorizeIf(Check::Always),
            ],
            Some(&actor),
            &rec,
            true,
        );

        assert_effects_agree(
            &resource,
            &[
                PolicyEffect::ForbidIf(unsupported),
                PolicyEffect::AuthorizeIf(Check::Always),
            ],
            Some(&actor),
            &rec,
            false,
        );
        assert_effects_agree(
            &resource,
            &[
                PolicyEffect::AuthorizeIf(Check::Always),
                PolicyEffect::ForbidIf(unsupported),
            ],
            Some(&actor),
            &rec,
            true,
        );

        assert_effects_agree(
            &resource,
            &[
                PolicyEffect::ForbidUnless(unsupported),
                PolicyEffect::AuthorizeIf(Check::Always),
            ],
            Some(&actor),
            &rec,
            false,
        );
        assert_effects_agree(
            &resource,
            &[
                PolicyEffect::AuthorizeIf(Check::Always),
                PolicyEffect::ForbidUnless(unsupported),
            ],
            Some(&actor),
            &rec,
            true,
        );
    }

    #[test]
    fn bypass_position_follows_ash_semantics() {
        static MIDDLE_BYPASS: &[PolicyDef] = &[
            PolicyDef::when(
                PolicyWhen::Always,
                &[PolicyEffect::AuthorizeIf(eq_true(flag_a_true))],
            ),
            PolicyDef::bypass(
                PolicyWhen::Always,
                &[PolicyEffect::AuthorizeIf(eq_true(flag_b_true))],
            ),
            PolicyDef::when(
                PolicyWhen::Always,
                &[PolicyEffect::AuthorizeIf(eq_true(flag_c_true))],
            ),
        ];
        let resource = semantics_resource(MIDDLE_BYPASS, &[]);
        let actor = Actor::new(Uuid::new_v4());

        for a in [false, true] {
            for b in [false, true] {
                for c in [false, true] {
                    let rec = fields! { "flag_a" => a, "flag_b" => b, "flag_c" => c };
                    let expected = a && (b || c);
                    assert_policies_agree(&resource, Some(&actor), &rec, expected);
                }
            }
        }

        static BYPASS_ONLY: &[PolicyDef] = &[PolicyDef::bypass(
            PolicyWhen::Always,
            &[PolicyEffect::AuthorizeIf(eq_true(flag_a_true))],
        )];
        let bypass_only = semantics_resource(BYPASS_ONLY, &[]);
        assert_policies_agree(
            &bypass_only,
            Some(&actor),
            &fields! { "flag_a" => true },
            true,
        );
        assert_policies_agree(
            &bypass_only,
            Some(&actor),
            &fields! { "flag_a" => false },
            false,
        );

        static TRAILING_BYPASS: &[PolicyDef] = &[
            PolicyDef::when(
                PolicyWhen::Always,
                &[PolicyEffect::AuthorizeIf(eq_true(flag_a_true))],
            ),
            PolicyDef::bypass(
                PolicyWhen::Always,
                &[PolicyEffect::AuthorizeIf(eq_true(flag_b_true))],
            ),
        ];
        let trailing = semantics_resource(TRAILING_BYPASS, &[]);
        for a in [false, true] {
            for b in [false, true] {
                let rec = fields! { "flag_a" => a, "flag_b" => b };
                assert_policies_agree(&trailing, Some(&actor), &rec, a);
            }
        }

        static INTERLEAVED: &[PolicyDef] = &[
            PolicyDef::bypass(
                PolicyWhen::Always,
                &[PolicyEffect::AuthorizeIf(Check::ActorAttributeEquals {
                    attr: "role",
                    value: ConstValue::Str("super"),
                })],
            ),
            PolicyDef::when(
                PolicyWhen::Always,
                &[PolicyEffect::AuthorizeIf(eq_true(flag_a_true))],
            ),
            PolicyDef::bypass(
                PolicyWhen::Always,
                &[PolicyEffect::AuthorizeIf(eq_true(flag_b_true))],
            ),
            PolicyDef::when(
                PolicyWhen::Always,
                &[PolicyEffect::AuthorizeIf(eq_true(flag_c_true))],
            ),
        ];
        let interleaved = semantics_resource(INTERLEAVED, &[]);
        let super_actor = Actor::new(Uuid::new_v4()).with("role", "super");
        let regular_actor = Actor::new(Uuid::new_v4()).with("role", "user");

        for a in [false, true] {
            for b in [false, true] {
                for c in [false, true] {
                    let rec = fields! { "flag_a" => a, "flag_b" => b, "flag_c" => c };
                    assert_policies_agree(&interleaved, Some(&super_actor), &rec, true);
                    assert_policies_agree(&interleaved, Some(&regular_actor), &rec, a && (b || c));
                }
            }
        }

        let system = Actor::system();
        assert_policies_agree(
            &resource,
            Some(&system),
            &fields! { "flag_a" => false, "flag_b" => false, "flag_c" => false },
            true,
        );
    }

    #[test]
    fn field_policy_forbid_only_and_ordered_clauses_agree() {
        static FIELD_POLICIES: &[FieldPolicyDef] = &[FieldPolicyDef::new(
            "secret",
            &[PolicyEffect::ForbidIf(eq_true(flag_a_true))],
        )];
        let resource = semantics_resource(&[], FIELD_POLICIES);
        let actor = Actor::new(Uuid::new_v4());

        let cond = field_read_condition(&resource, "secret", Some(&actor)).unwrap();
        assert_eq!(cond, Some(Filter::false_()));
        for flag in [false, true] {
            let rec = fields! { "flag_a" => flag, "secret" => "top" };
            let hidden = hidden_fields(&resource, Some(&actor), &rec).unwrap();
            assert!(hidden.contains(&"secret"));
        }

        let system = Actor::system();
        assert_eq!(
            field_read_condition(&resource, "secret", Some(&system)).unwrap(),
            None
        );
        assert!(
            hidden_fields(
                &resource,
                Some(&system),
                &fields! { "flag_a" => true, "secret" => "top" },
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn expr_check_missing_actor_short_circuits_and_missing_attr_fills_null() {
        fn check_is_nil_actor_id() -> Expr {
            Expr::actor("id").is_nil()
        }
        fn check_actor_suspended_nil() -> Expr {
            Expr::actor("suspended_at").is_nil()
        }
        let resource = semantics_resource(&[], &[]);
        let rec = fields! { "flag_a" => true };

        // Anonymous actor + `^actor(id)` MUST NOT authorize even via `is_nil(^actor(id))`!
        let anon_effects = [PolicyEffect::AuthorizeIf(Check::Expr(ExprSource::dynamic(
            check_is_nil_actor_id,
        )))];
        assert_effects_agree(&resource, &anon_effects, None, &rec, false);

        // Present actor with missing `suspended_at` fills to Null -> `is_nil` is true!
        let user = Actor::new(Uuid::new_v4());
        let suspended_effects = [PolicyEffect::AuthorizeIf(Check::Expr(ExprSource::dynamic(
            check_actor_suspended_nil,
        )))];
        assert_effects_agree(&resource, &suspended_effects, Some(&user), &rec, true);

        let suspended_user = Actor::new(Uuid::new_v4()).with("suspended_at", "2026-01-01");
        assert_effects_agree(
            &resource,
            &suspended_effects,
            Some(&suspended_user),
            &rec,
            false,
        );
    }
}
