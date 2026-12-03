use crate::action::{ActionDef, ActionKind};
use crate::actor::{Actor, ActorId};
use crate::data_layer::Sort;
use crate::error::{Error, Result};
use crate::filter::Filter;
use crate::resource::ResourceDef;
use crate::value::{ConstValue, FieldMap};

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
    IsNil {
        field: &'static str,
    },
    Eq {
        field: &'static str,
        value: ConstValue,
    },
    And(&'static [Check]),
    Or(&'static [Check]),
}

pub fn compile_read_filter(
    resource: &ResourceDef,
    action: &ActionDef,
    actor: Option<&Actor>,
) -> Result<Option<Filter>> {
    if actor.is_some_and(Actor::is_system) || resource.policies.is_empty() {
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

    let (bypass_policies, normal_policies): (Vec<_>, Vec<_>) =
        applicable.into_iter().partition(|p| p.bypass);

    let mut bypass_filters = Vec::new();
    for bp in bypass_policies {
        let f = policy_to_filter(resource, bp, actor)?;
        if f == Filter::True {
            return Ok(None);
        }
        bypass_filters.push(f);
    }

    if normal_policies.is_empty() {
        if bypass_filters.is_empty() {
            return Err(Error::Forbidden);
        }
        return Ok(Some(Filter::or(bypass_filters)));
    }

    let mut parts = Vec::new();
    for policy in normal_policies {
        parts.push(policy_to_filter(resource, policy, actor)?);
    }
    let normal_filter = Filter::and(parts);

    if bypass_filters.is_empty() {
        Ok(Some(normal_filter))
    } else {
        let combined_bypass = Filter::or(bypass_filters);
        Ok(Some(Filter::or([combined_bypass, normal_filter])))
    }
}

pub fn authorize_write(
    resource: &ResourceDef,
    action: &ActionDef,
    actor: Option<&Actor>,
    record: Option<&FieldMap>,
) -> Result<()> {
    if actor.is_some_and(Actor::is_system) || resource.policies.is_empty() {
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

    let (bypass_policies, normal_policies): (Vec<_>, Vec<_>) =
        applicable.into_iter().partition(|p| p.bypass);

    for bypass in bypass_policies {
        if eval_policy(resource, bypass, actor, record)? {
            return Ok(());
        }
    }

    if normal_policies.is_empty() {
        return Err(Error::Forbidden);
    }

    for policy in normal_policies {
        if !eval_policy(resource, policy, actor, record)? {
            return Err(Error::Forbidden);
        }
    }
    Ok(())
}

fn policy_to_filter(
    resource: &ResourceDef,
    policy: &PolicyDef,
    actor: Option<&Actor>,
) -> Result<Filter> {
    effects_to_filter(resource, policy.checks, actor)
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
pub fn effects_to_filter(
    resource: &ResourceDef,
    effects: &[PolicyEffect],
    actor: Option<&Actor>,
) -> Result<Filter> {
    let mut forbids = Vec::new();
    let mut authorizes = Vec::new();

    for effect in effects {
        match effect {
            PolicyEffect::ForbidIf(check) => match check_outcome(resource, check, actor)? {
                CheckOutcome::Filter(f) => forbids.push(!f),
                CheckOutcome::Unsupported => forbids.push(Filter::False),
            },
            PolicyEffect::ForbidUnless(check) => match check_outcome(resource, check, actor)? {
                CheckOutcome::Filter(f) => forbids.push(f),
                CheckOutcome::Unsupported => forbids.push(Filter::False),
            },
            PolicyEffect::AuthorizeIf(check) => match check_outcome(resource, check, actor)? {
                CheckOutcome::Filter(f) => authorizes.push(f),
                CheckOutcome::Unsupported => authorizes.push(Filter::False),
            },
            PolicyEffect::AuthorizeUnless(check) => match check_outcome(resource, check, actor)? {
                CheckOutcome::Filter(f) => authorizes.push(!f),
                CheckOutcome::Unsupported => authorizes.push(Filter::False),
            },
        }
    }

    let auth_filter = if authorizes.is_empty() {
        Filter::True
    } else {
        Filter::or(authorizes)
    };

    if forbids.is_empty() {
        Ok(auth_filter)
    } else {
        let mut all = forbids;
        all.push(auth_filter);
        Ok(Filter::and(all))
    }
}

/// Whether a check holds for `actor` on `record`: true, false, or unknown where the
/// check can't be evaluated and the policy must fail closed.
enum CheckEval {
    True,
    False,
    Unsupported,
}

pub fn eval_policy_effects(
    resource: &ResourceDef,
    effects: &[PolicyEffect],
    actor: Option<&Actor>,
    record: Option<&FieldMap>,
) -> Result<bool> {
    if actor.is_some_and(Actor::is_system) {
        return Ok(true);
    }
    for effect in effects {
        match effect {
            PolicyEffect::ForbidIf(check) => match eval_check(resource, check, actor, record)? {
                // Unknown fails closed: a deny check it can't evaluate denies.
                CheckEval::True | CheckEval::Unsupported => return Ok(false),
                CheckEval::False => {}
            },
            PolicyEffect::ForbidUnless(check) => {
                match eval_check(resource, check, actor, record)? {
                    CheckEval::True => {}
                    CheckEval::False | CheckEval::Unsupported => return Ok(false),
                }
            }
            _ => {}
        }
    }

    let mut has_authorizes = false;
    for effect in effects {
        match effect {
            PolicyEffect::AuthorizeIf(check) => {
                has_authorizes = true;
                if matches!(eval_check(resource, check, actor, record)?, CheckEval::True) {
                    return Ok(true);
                }
            }
            PolicyEffect::AuthorizeUnless(check) => {
                has_authorizes = true;
                if matches!(
                    eval_check(resource, check, actor, record)?,
                    CheckEval::False
                ) {
                    return Ok(true);
                }
            }
            _ => {}
        }
    }

    if !has_authorizes {
        return Ok(true);
    }

    Ok(false)
}

fn eval_policy(
    resource: &ResourceDef,
    policy: &PolicyDef,
    actor: Option<&Actor>,
    record: Option<&FieldMap>,
) -> Result<bool> {
    eval_policy_effects(resource, policy.checks, actor, record)
}

impl Check {
    /// The record's fields this check reads.
    pub fn fields(&self, out: &mut Vec<&'static str>) {
        match self {
            Check::RelatesToActor { field } | Check::IsNil { field } | Check::Eq { field, .. } => {
                out.push(field)
            }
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
    let mut fields = Vec::new();
    for policy in resource.field_policies {
        for effect in policy.checks {
            let (PolicyEffect::AuthorizeIf(check)
            | PolicyEffect::AuthorizeUnless(check)
            | PolicyEffect::ForbidIf(check)
            | PolicyEffect::ForbidUnless(check)) = effect;
            check.fields(&mut fields);
        }
    }
    fields
}

pub fn redact_fields(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    fields: &mut FieldMap,
) -> Result<()> {
    // Every policy checks the record as it was read, then the fields they hide go: one
    // hidden first mustn't read as nil to a policy checking it after.
    for field in hidden_fields(resource, actor, fields)? {
        fields.insert(field.to_string(), crate::value::Value::Null);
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
    if actor.is_some_and(Actor::is_system) {
        return Ok(Vec::new());
    }
    let mut hidden: Vec<_> = resource
        .attributes
        .iter()
        .filter(|attr| resource.sensitive_attribute(attr.name))
        .map(|attr| attr.name)
        .collect();
    for fp in resource.field_policies {
        if !eval_policy_effects(resource, fp.checks, actor, Some(record))? {
            hidden.push(fp.field);
        }
    }
    for calc in resource.calculations {
        if record.contains_key(calc.name)
            && !crate::derived::calculation_visible(resource, actor, record, calc.name)?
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
    actor: Option<&Actor>,
) -> Result<Option<Filter>> {
    let conditions: Vec<Filter> = fields
        .iter()
        .map(|field| field_read_condition(resource, field, actor))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    Ok(match Filter::and(conditions) {
        Filter::True => None,
        condition => Some(condition),
    })
}

/// Where `actor` may read `field` of `resource` under its field policies, as a filter on
/// the record, including calculation dependencies unless declassified. `None` means
/// unrestricted visibility. Primary keys remain readable.
pub fn field_read_condition(
    resource: &ResourceDef,
    field: &str,
    actor: Option<&Actor>,
) -> Result<Option<Filter>> {
    if resource.sensitive_attribute(field) && !actor.is_some_and(Actor::is_system) {
        return Ok(Some(Filter::False));
    }

    if actor.is_some_and(Actor::is_system) {
        return Ok(None);
    }
    if resource.primary_key().is_some_and(|pk| pk.name == field) {
        return Ok(None);
    }
    field_condition_inner(resource, field, actor, &mut Vec::new())
}

fn field_condition_inner(
    resource: &ResourceDef,
    field: &str,
    actor: Option<&Actor>,
    visiting: &mut Vec<String>,
) -> Result<Option<Filter>> {
    if resource.sensitive_attribute(field) && !actor.is_some_and(Actor::is_system) {
        return Ok(Some(Filter::False));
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
        .map(|policy| effects_to_filter(resource, policy.checks, actor))
        .collect::<Result<Vec<_>>>()?;
    if let Some(calc) = resource.calculation(field) {
        let dependencies = calc.validate_dependencies(resource)?;
        if !calc.declassify {
            for dependency in dependencies {
                conditions.extend(field_condition_inner(
                    resource, dependency, actor, visiting,
                )?);
            }
        }
    }
    visiting.pop();
    Ok(match Filter::and(conditions) {
        Filter::True => None,
        condition => Some(condition),
    })
}

/// A client's filter on `resource`, as `actor` may run it: a field a field policy hides
/// reads as null where it's hidden, as Ash reads a client's reference to it (`if <policy>
/// then field else nil`). A filter can't find records by values the actor can't see.
///
/// Null makes a comparison unknown, which a filter excludes even negated, so a comparison
/// on a hidden field holds only where the field may be read, and its negation too.
/// Whether the field is nil holds wherever it's hidden.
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

pub(crate) fn guard_client_fields(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    filter: Filter,
    positive: bool,
) -> Result<Filter> {
    let guard_all = |parts: Vec<Filter>| -> Result<Vec<Filter>> {
        parts
            .into_iter()
            .map(|part| guard_client_fields(resource, actor, part, positive))
            .collect()
    };
    Ok(match filter {
        Filter::DataLayer(_) | Filter::Keyset(_) => {
            return Err(Error::Invalid(
                "client expressions cannot contain trusted data-layer or keyset nodes".into(),
            ));
        }
        Filter::True | Filter::False | Filter::Traversal(_) => filter,
        Filter::In(_, values) if values.is_empty() => Filter::False,
        Filter::Client(input) => guard_client_fields(resource, actor, input.0, positive)?,
        Filter::And(parts) => Filter::and(guard_all(parts)?),
        Filter::Or(parts) => Filter::or(guard_all(parts)?),
        Filter::Not(inner) => !guard_client_fields(resource, actor, *inner, !positive)?,
        // The related rows a client's filter reaches are those the actor may read, as Ash
        // adds the destination read's authorization filter to each relationship path in
        // a client's filter: a filter can't find records by related rows hidden from it.
        Filter::Related {
            relationship,
            filter,
        } => match resource.relationship(&relationship) {
            Some(rel) => {
                let dest = (rel.destination)();
                let inner = guard_client_fields(dest, actor, *filter, true)?;
                Filter::related(relationship, inner)
            }
            None => Filter::Related {
                relationship,
                filter,
            },
        },
        Filter::Projected(_) => filter,
        leaf => {
            let mut fields = Vec::new();
            leaf.collect_fields(&mut fields);
            let condition = match fields.first() {
                Some(field) => field_read_condition(resource, field, actor)?,
                None => None,
            };
            let is_nil = matches!(&leaf, Filter::IsNil(_) | Filter::Eq(_, crate::Value::Null));
            let is_not_nil = matches!(&leaf, Filter::Ne(_, crate::Value::Null));
            let leaf = if fields.first().is_some_and(|field| {
                resource.calculation(field).is_some() || resource.aggregate(field).is_some()
            }) {
                Filter::Projected(Box::new(leaf))
            } else {
                leaf
            };
            match condition {
                None => leaf,
                Some(condition) if is_nil => Filter::or([!condition, leaf]),
                Some(condition) if is_not_nil => Filter::and([condition, leaf]),
                // Negated, `not (c and leaf)` would hold where it's hidden: `not c or leaf`
                // negates to `c and not leaf`.
                Some(condition) if positive => Filter::and([condition, leaf]),
                Some(condition) => Filter::or([!condition, leaf]),
            }
        }
    })
}

/// A client's sort on `resource`, as `actor` may run it: a field a field policy hides
/// sorts as null where it's hidden, as Ash sorts by a client's reference to it.
pub fn guard_input_sort(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    sorts: Vec<Sort>,
) -> Result<Vec<Sort>> {
    sorts
        .into_iter()
        .map(|sort| {
            let guard = field_read_condition(resource, &sort.field, actor)?;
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
pub fn write_filter(
    resource: &ResourceDef,
    action: &ActionDef,
    actor: Option<&Actor>,
) -> Result<Filter> {
    if actor.is_some_and(Actor::is_system) || resource.policies.is_empty() {
        return Ok(Filter::True);
    }
    let applicable: Vec<_> = resource
        .policies
        .iter()
        .filter(|policy| policy.applies(action))
        .collect();
    if applicable.is_empty() {
        return Ok(Filter::False);
    }
    let (bypass_policies, normal_policies): (Vec<_>, Vec<_>) =
        applicable.into_iter().partition(|p| p.bypass);
    let bypass: Vec<Filter> = bypass_policies
        .into_iter()
        .map(|policy| policy_to_filter(resource, policy, actor))
        .collect::<Result<_>>()?;
    let normal = if normal_policies.is_empty() {
        Filter::False
    } else {
        Filter::and(
            normal_policies
                .into_iter()
                .map(|policy| policy_to_filter(resource, policy, actor))
                .collect::<Result<Vec<_>>>()?,
        )
    };
    Ok(if bypass.is_empty() {
        normal
    } else {
        Filter::or(bypass.into_iter().chain([normal]))
    })
}

/// `check` as a filter on `resource`'s records, for `actor`. A check that can't be
/// evaluated compiles to false; policy effects that must fail closed treat it as
/// unknown instead.
pub fn check_to_filter(
    resource: &ResourceDef,
    check: &Check,
    actor: Option<&Actor>,
) -> Result<Filter> {
    Ok(match check_outcome(resource, check, actor)? {
        CheckOutcome::Filter(filter) => filter,
        CheckOutcome::Unsupported => Filter::False,
    })
}

/// `check` as a filter, or [`CheckOutcome::Unsupported`] where the actor's key can't be
/// compared with the field at all.
fn check_outcome(
    resource: &ResourceDef,
    check: &Check,
    actor: Option<&Actor>,
) -> Result<CheckOutcome> {
    Ok(match check {
        Check::Always => CheckOutcome::Filter(Filter::True),
        Check::ActorPresent => CheckOutcome::Filter(if actor.is_some() {
            Filter::True
        } else {
            Filter::False
        }),
        Check::RelatesToActor { field } => relates_to_actor(resource, field, actor),
        Check::ActorAttributeEquals { attr, value } => {
            CheckOutcome::Filter(if actor.is_some_and(|actor| actor.attr_eq(attr, *value)) {
                Filter::True
            } else {
                Filter::False
            })
        }
        Check::IsNil { field } => CheckOutcome::Filter(Filter::is_nil(*field)),
        Check::Eq { field, value } => CheckOutcome::Filter(Filter::eq(*field, *value)),
        Check::And(checks) => {
            let mut parts = Vec::new();
            let mut unsupported = false;
            for check in *checks {
                match check_outcome(resource, check, actor)? {
                    // One false part is false however unknown the rest are.
                    CheckOutcome::Filter(Filter::False) => {
                        return Ok(CheckOutcome::Filter(Filter::False));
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
                match check_outcome(resource, check, actor)? {
                    // One true part is true however unknown the rest are.
                    CheckOutcome::Filter(Filter::True) => {
                        return Ok(CheckOutcome::Filter(Filter::True));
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
        return CheckOutcome::Filter(Filter::False);
    };
    // An actor built from a record of another resource is not the principal a field
    // relates to, however equal their keys are.
    if let (Some(actual), Some(expected)) = (actor.resource(), resource.actor_resource_for(field))
        && actual != expected
    {
        return CheckOutcome::Filter(Filter::False);
    }
    match crate::input::field_type(resource, field) {
        Some(ty) if ActorId::supports_key_type(ty) => match actor.id.value_for(ty) {
            Some(id) => CheckOutcome::Filter(Filter::eq(field, id)),
            None => CheckOutcome::Filter(Filter::False),
        },
        // A case-insensitive, date-like or otherwise string-backed field never holds an
        // actor's key, and a field with no attribute type can't be compared either.
        _ => CheckOutcome::Unsupported,
    }
}

fn eval_check(
    resource: &ResourceDef,
    check: &Check,
    actor: Option<&Actor>,
    record: Option<&FieldMap>,
) -> Result<CheckEval> {
    Ok(match check_outcome(resource, check, actor)? {
        CheckOutcome::Unsupported => CheckEval::Unsupported,
        CheckOutcome::Filter(filter) => {
            let holds = match record {
                Some(record) => filter.matches(record),
                None => matches!(filter, Filter::True),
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
        attributes: &[],
        relationships: &[],
        actions: &[ActionDef::read("read").primary()],
        policies: &[PolicyDef::when(
            PolicyWhen::ActionType(ActionKind::Read),
            &[PolicyEffect::AuthorizeIf(Check::And(&[
                Check::IsNil {
                    field: "representative_id",
                },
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
    fn actor_with_another_key_type_relates_to_nothing() {
        let owner = Uuid::new_v4();
        for actor in [Actor::new(7_i64), Actor::new(owner.to_string())] {
            let filter = compile_read_filter(&THING, &THING.actions[0], Some(&actor))
                .unwrap()
                .unwrap();
            assert_eq!(filter, Filter::False);
            assert!(!filter.matches(&fields! { "owner_id" => owner }));
        }
    }

    #[test]
    fn missing_actor_matches_nothing_on_relates_to_actor() {
        let filter = compile_read_filter(&THING, &THING.actions[0], None)
            .unwrap()
            .unwrap();
        assert!(!filter.matches(&fields! { "owner_id" => Uuid::new_v4() }));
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
        let as_customer = compile_read_filter(&QUEUE, &QUEUE.actions[0], Some(&customer))
            .unwrap()
            .unwrap();

        assert!(as_rep.matches(&unassigned));
        assert!(!as_rep.matches(&assigned));
        assert!(!as_customer.matches(&unassigned));
    }
}
