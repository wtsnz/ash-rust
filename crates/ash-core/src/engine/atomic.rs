//! Planning an update or destroy as one statement, as Ash's `fully_atomic_changeset`
//! does: the values an update sets as expressions over the stored record, and the
//! conditions (the action's validations, the write policies, the lock version) under
//! which it fails, each with its error. It can't be planned when something in it needs
//! the record in memory: a `before_action` hook, a change or validation function,
//! managed relationships, or a hard destroy's cascades.

use crate::action::{
    ActionDef, ActionKind, Change, DynamicAfterActionHook, DynamicAfterTransactionHook,
    PersistKind, Validation,
};
use crate::actor::Actor;
use crate::atomic::{Atomic, AtomicCondition, AtomicContext, AtomicExpr, AtomicUpdate};
use crate::error::{Error, Result};
use crate::filter::Filter;
use crate::pipeline::{check_builtin_validation, pk_name, validate_given};
use crate::policy::write_filter;
use crate::resource::{AttrType, OnDelete, RelKind, ResourceDef};
use crate::value::{FieldMap, Value};

/// An update planned as one statement, with the hooks that run after it.
pub(crate) struct AtomicPlan {
    pub update: AtomicUpdate,
    /// What a data layer that can't raise in its statement checks as filters instead.
    pub guards: Guards,
    pub after_actions: Vec<DynamicAfterActionHook>,
    pub after_transactions: Vec<DynamicAfterTransactionHook>,
}

/// What an atomic update checks as filters where the data layer can't raise in its
/// statement, as Ash filters an update by its lock version (`optimistic_lock`) and
/// authorizes one by filter (`authorize_with: :filter`): an update that changes nothing
/// failed one of them.
#[derive(Clone, Debug, Default)]
pub(crate) struct Guards {
    /// Each lock version attribute and the version the record must still have (`None` when
    /// the stored attribute was null).
    pub versions: Vec<(&'static str, Option<i64>)>,
    /// The records the write policies let the actor change.
    pub policy: Option<Filter>,
}

impl Guards {
    pub(crate) fn filter(&self) -> Option<Filter> {
        let mut filters: Vec<Filter> = self
            .versions
            .iter()
            .map(|(field, expected)| match expected {
                Some(n) => Filter::eq(*field, Value::Int(*n)),
                None => Filter::is_nil(*field),
            })
            .collect();
        filters.extend(self.policy.clone());
        match filters.len() {
            0 => None,
            1 => filters.pop(),
            _ => Some(Filter::and(filters)),
        }
    }

    /// Why an update of record `id` changed nothing: it's gone or hidden by `scope` /
    /// `finding_read` (`Error::StaleRecord` for a record already read, `Error::NotFound`
    /// by id), its version moved on, or the policies don't let the actor change it.
    pub(crate) async fn unchanged<D: crate::data_layer::DataLayer>(
        &self,
        ctx: &crate::context::Context<D>,
        resource: &'static ResourceDef,
        action: &ActionDef,
        id: Value,
        scope: Option<&Filter>,
        stale_if_missing: bool,
    ) -> Error {
        let missing = || {
            if stale_if_missing {
                Error::StaleRecord {
                    resource: resource.name,
                    id: id.clone(),
                }
            } else {
                Error::NotFound
            }
        };
        if self.policy.is_none() && (stale_if_missing || self.versions.is_empty()) {
            return missing();
        }
        let Ok(mut query) = atomic_query(ctx, resource, action, id.clone(), scope) else {
            return missing();
        };
        query.filter = match query
            .filter
            .map(|filter| {
                crate::plan_filter(
                    resource,
                    ctx.authorization_actor(),
                    query.tenant.as_deref(),
                    crate::TrustedExpr::Filter(filter),
                )
            })
            .transpose()
        {
            Ok(filter) => filter,
            Err(err) => return err,
        };
        let stored = match ctx
            .raw_data()
            .run_query(&crate::QueryPlan::new(ctx, resource, &query))
            .await
        {
            Ok(rows) => rows.into_iter().next(),
            Err(err) => return err,
        };
        match stored {
            None => missing(),
            Some(row)
                if self.versions.iter().any(|(field, expected)| {
                    row.get(*field).and_then(Value::as_int) != *expected
                }) =>
            {
                Error::StaleRecord {
                    resource: resource.name,
                    id,
                }
            }
            Some(_) if self.policy.is_some() => Error::Forbidden,
            Some(_) => missing(),
        }
    }
}

pub(crate) async fn run_atomic_update<D: crate::data_layer::DataLayer>(
    ctx: &crate::context::Context<D>,
    resource: &'static ResourceDef,
    action: &ActionDef,
    id: Value,
    update: &AtomicUpdate,
    guards: Option<&Filter>,
    scope: Option<&Filter>,
) -> Result<Option<FieldMap>> {
    let mut query = atomic_query(ctx, resource, action, id, scope)?;
    query.filter = crate::pipeline::and_filters(query.filter, guards.cloned());
    Ok(ctx
        .raw_data()
        .update_atomic(&crate::AtomicUpdatePlan::new(ctx, resource, &query, update))
        .await?
        .into_iter()
        .next())
}

/// Deletes record `id` as `ctx` sees it, as one statement, as [`run_atomic_update`]
/// updates it: when none of `conditions` holds. Returns what it held, or `None` when
/// there's no such record.
pub(crate) async fn run_atomic_destroy<D: crate::data_layer::DataLayer>(
    ctx: &crate::context::Context<D>,
    resource: &'static ResourceDef,
    action: &ActionDef,
    id: Value,
    conditions: &[AtomicCondition],
    scope: Option<&Filter>,
) -> Result<Option<FieldMap>> {
    let query = atomic_query(ctx, resource, action, id, scope)?;
    Ok(ctx
        .raw_data()
        .destroy_atomic(&crate::AtomicDestroyPlan::new(
            ctx, resource, &query, conditions,
        ))
        .await?
        .into_iter()
        .next())
}

/// The read that finds the record an update or destroy of `action` changes: the one it
/// upgrades with, else the primary read.
pub(crate) fn finding_read(
    resource: &'static ResourceDef,
    action: &ActionDef,
) -> Result<Option<&'static ActionDef>> {
    match action.atomic_upgrade_with {
        Some(name) => resource
            .action(name)
            .map(Some)
            .ok_or_else(|| Error::UnknownAction {
                resource: resource.name,
                name: name.to_string(),
            }),
        None => Ok(resource.primary_read()),
    }
}

/// The records `actor` may read through `read`, the read that finds an update's or
/// destroy's record by id: its filters and its policies, as a filter. AshGraphql and
/// AshTypescript find the record so, running the update or destroy over a query of the
/// read action (`Ash.bulk_update(query, ...)`), whose policies filter what it finds: a
/// record the actor can't read isn't found. `None` where there's no read.
pub(crate) fn read_scope(
    resource: &'static ResourceDef,
    read: Option<&ActionDef>,
    actor: Option<&Actor>,
) -> Result<Option<Filter>> {
    let Some(read) = read else {
        return Ok(None);
    };
    let policies = crate::policy::compile_read_filter(resource, read, actor)?;
    Ok(Some(Filter::and(
        resource.read_filter(read).into_iter().chain(policies),
    )))
}

/// The query selecting record `id` for an atomic statement of `action`: by its primary
/// key, in the context's tenant, within `scope`, the read that finds it; or, given none,
/// through the read `action` upgrades with.
fn atomic_query<D>(
    ctx: &crate::context::Context<D>,
    resource: &'static ResourceDef,
    action: &ActionDef,
    id: Value,
    scope: Option<&Filter>,
) -> Result<crate::data_layer::CompiledQuery> {
    let pk = pk_name(resource)?;
    let (filter, tenant) = crate::pipeline::apply_tenant_scope(
        resource,
        Some(Filter::eq(pk, id.clone())),
        ctx.tenant().map(str::to_owned),
    )?;
    let filter = match scope {
        Some(scope) => crate::pipeline::and_filters(filter, Some(scope.clone())),
        None => {
            let read = finding_read(resource, action)?;
            crate::pipeline::and_filters(filter, read.and_then(|read| resource.read_filter(read)))
        }
    };
    Ok(crate::data_layer::CompiledQuery {
        filter,
        tenant,
        actor: ctx.authorization_actor().cloned(),
        limit: Some(1),
        ..crate::data_layer::CompiledQuery::default()
    })
}

/// Whether `action` is subject to `require_atomic`: updates and soft destroys, as in Ash.
/// Hard destroys and creates are never required to be atomic.
pub(crate) fn requires_atomic(action: &ActionDef) -> bool {
    action.require_atomic
        && match action.kind {
            ActionKind::Update => true,
            ActionKind::Destroy => action.soft,
            _ => false,
        }
}

/// How a write is being executed when deciding whether it must and can run atomically.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AtomicScope {
    /// Updating or destroying a record by id, before reading it.
    ById,
    /// Updating or destroying a record already in hand (a changeset commit).
    ByRecord {
        has_before_actions: bool,
        has_managed_relationships: bool,
    },
    /// Pre-flight check before reading a record, applying changes, or preparing a bulk
    /// batch. Does not reject on write policies so changeset construction keeps policy
    /// enforcement at commit time.
    Preflight {
        /// Whether an optimistic lock will be read from the record before writing
        /// (by-id writes and soft bulk destroys).
        defer_optimistic_lock: bool,
        has_before_actions: bool,
        has_managed_relationships: bool,
        /// Action-level bulk preflight before per-row inputs are known: built-in
        /// validations on accepted fields not overwritten by changes may be satisfied
        /// by caller input.
        assume_accepted_known: bool,
    },
}

impl AtomicScope {
    pub(crate) const fn preflight(defer_optimistic_lock: bool) -> Self {
        Self::Preflight {
            defer_optimistic_lock,
            has_before_actions: false,
            has_managed_relationships: false,
            assume_accepted_known: false,
        }
    }
}

/// A record's primary key and the optimistic lock versions it must still hold.
pub(crate) type ExpectedVersions = (Value, Vec<(&'static str, Option<i64>)>);

/// The outcome of [`decide_atomic`]: either an atomic plan to execute, or permission
/// to take the non-atomic fallback path.
pub(crate) enum AtomicDecision {
    RunAtomic(Box<AtomicPlan>),
    Fallback,
}

/// Expected optimistic lock versions read from `existing`, if `action` locks.
pub(crate) fn expected_versions_of(
    resource: &'static ResourceDef,
    action: &ActionDef,
    existing: &FieldMap,
) -> Result<Option<ExpectedVersions>> {
    if !action.has_optimistic_lock() {
        return Ok(None);
    }
    let id = crate::value::required_pk(existing, pk_name(resource)?)?;
    let versions: Vec<(&'static str, Option<i64>)> = action
        .optimistic_locks()
        .map(|version| (version, existing.get(version).and_then(Value::as_int)))
        .collect();
    Ok(Some((id, versions)))
}

/// Single decision point for whether a write must run atomically, whether it can, and
/// what happens if not.
///
/// - When the data layer does not support atomic updates (`can_update_atomically() == false`),
///   returns `Ok(AtomicDecision::Fallback)`, matching Elixir Ash (`Ash.Actions.Update`
///   raises `MustBeAtomic` only on atomic-capable data layers).
/// - On an atomic-capable data layer, for updates and soft destroys with
///   `require_atomic == true`: if any change, validation, hook, managed relationship, or
///   condition (on a backend without `can_raise_atomically`) cannot run atomically, returns
///   `Err(Error::MustBeAtomic { resource, action, reason })` before any side effect.
/// - With `require_atomic == false`: returns `Ok(AtomicDecision::Fallback)` when not
///   atomic, keeping the read-then-write fallback.
/// - For hard destroys: `require_atomic` does not apply (matching Ash). By-id hard
///   destroys run atomically when possible and otherwise fall back; by-record hard
///   destroys always fall back.
pub(crate) fn decide_atomic<D: crate::data_layer::DataLayer>(
    ctx: &crate::context::Context<D>,
    resource: &'static ResourceDef,
    action: &'static ActionDef,
    scope: AtomicScope,
    input: PlanInput<'_>,
) -> Result<AtomicDecision> {
    let is_update = action.kind == ActionKind::Update;
    let is_soft_destroy = action.kind == ActionKind::Destroy && action.soft;
    let is_hard_destroy = action.kind == ActionKind::Destroy && !action.soft;

    if !is_update && !is_soft_destroy && !is_hard_destroy {
        return Ok(AtomicDecision::Fallback);
    }

    let must_be_atomic = requires_atomic(action);
    let on_not_atomic = |reason: String| -> Result<AtomicDecision> {
        if must_be_atomic {
            Err(Error::MustBeAtomic {
                resource: resource.name,
                action: action.name,
                reason,
            })
        } else {
            Ok(AtomicDecision::Fallback)
        }
    };

    // Hard destroys are only upgraded to atomic statements by-id, never for a record
    // already in hand, and never require atomic execution (matching Ash).
    if is_hard_destroy {
        if !matches!(scope, AtomicScope::ById) {
            return Ok(AtomicDecision::Fallback);
        }
        if action.has_optimistic_lock() || !ctx.raw_data().can_destroy_atomically(resource) {
            return Ok(AtomicDecision::Fallback);
        }
        return match plan_update(resource, action, input, true, false)? {
            Ok(plan) => Ok(AtomicDecision::RunAtomic(Box::new(plan))),
            Err(_) => Ok(AtomicDecision::Fallback),
        };
    }

    // Update or soft destroy: data layers without atomic update support keep the
    // read-then-write fallback, matching Elixir Ash (`Ash.Actions.Update`).
    if !ctx.raw_data().can_update_atomically(resource) {
        return Ok(AtomicDecision::Fallback);
    }

    let (has_before_actions, has_managed_relationships) = match scope {
        AtomicScope::ByRecord {
            has_before_actions,
            has_managed_relationships,
        }
        | AtomicScope::Preflight {
            has_before_actions,
            has_managed_relationships,
            ..
        } => (has_before_actions, has_managed_relationships),
        AtomicScope::ById => (false, false),
    };
    if has_before_actions {
        return on_not_atomic("it has a before_action hook".into());
    }
    if has_managed_relationships {
        return on_not_atomic("it manages relationships".into());
    }

    // A by-id or bulk soft destroy with an optimistic lock needs the version as read,
    // so we verify everything else can run atomically first and, if it can, let the
    // caller read the record and execute its atomic update with that version.
    let defer_lock = action.has_optimistic_lock()
        && input.expected_versions.is_none()
        && matches!(
            scope,
            AtomicScope::ById
                | AtomicScope::Preflight {
                    defer_optimistic_lock: true,
                    ..
                }
        );
    let authorize = !matches!(scope, AtomicScope::Preflight { .. });
    let assume_accepted_known = matches!(
        scope,
        AtomicScope::Preflight {
            assume_accepted_known: true,
            ..
        }
    );

    match plan_update(resource, action, input, authorize, assume_accepted_known)? {
        Ok(_) if defer_lock => Ok(AtomicDecision::Fallback),
        Ok(plan) => Ok(AtomicDecision::RunAtomic(Box::new(plan))),
        Err(reason) => on_not_atomic(reason),
    }
}

/// What a planned update starts from.
pub(crate) struct PlanInput<'a> {
    pub actor: Option<&'a Actor>,
    pub authorization_actor: Option<&'a Actor>,
    pub tenant: Option<&'a str>,
    /// Values set outright: the accepted input, or what a changeset already changes.
    pub sets: FieldMap,
    /// Accepted/forced inputs stripped from `sets` because they equal the existing
    /// record: still known for upfront built-in validations without writing stale
    /// unchanged values back over concurrent updates.
    pub unchanged: Option<&'a FieldMap>,
    pub arguments: &'a FieldMap,
    /// The record's id, for the error, and each lock version it must still have, as read.
    pub expected_versions: Option<ExpectedVersions>,
    /// Whether the action's after-action and after-transaction changes are this plan's
    /// to run: not when a changeset already holds them.
    pub collect_hooks: bool,
    /// Whether the data layer raises a condition's error within its statement, as Ash's
    /// data layers that can `expr_error`. One that can't runs no plan with conditions.
    pub can_raise: bool,
    /// Enforce optimistic locks via `Guards::versions` (`WHERE` filter) instead of
    /// statement-level `ash_raise_error`, so stale rows in transactional bulk updates
    /// match 0 rows without aborting an open Postgres transaction.
    pub filter_optimistic_locks: bool,
}

impl<'a> PlanInput<'a> {
    pub(crate) fn for_ctx<D: crate::data_layer::DataLayer>(
        ctx: &'a crate::context::Context<D>,
        resource: &'static ResourceDef,
        sets: FieldMap,
        arguments: &'a FieldMap,
    ) -> Self {
        Self {
            actor: ctx.actor(),
            authorization_actor: ctx.authorization_actor(),
            tenant: ctx.tenant(),
            sets,
            unchanged: None,
            arguments,
            expected_versions: None,
            collect_hooks: false,
            can_raise: ctx.raw_data().can_raise_atomically(resource),
            filter_optimistic_locks: false,
        }
    }

    pub(crate) fn with_unchanged(mut self, unchanged: &'a FieldMap) -> Self {
        self.unchanged = Some(unchanged);
        self
    }

    pub(crate) fn with_expected_versions(
        mut self,
        expected_versions: Option<ExpectedVersions>,
    ) -> Self {
        self.expected_versions = expected_versions;
        self
    }

    pub(crate) fn collect_hooks(mut self) -> Self {
        self.collect_hooks = true;
        self
    }

    pub(crate) fn filter_optimistic_locks(mut self) -> Self {
        self.filter_optimistic_locks = true;
        self
    }
}

/// Plans `action` on `resource` as one statement: an update, or a soft destroy, which
/// Ash runs as an update. A hard destroy's plan sets nothing: it deletes when none of
/// its conditions holds. `Ok(Err(reason))` when it can't be planned; `Err` when it fails
/// whatever the record (a value of the wrong type, a validation of a value it sets, a
/// policy no record passes).
fn plan_update(
    resource: &'static ResourceDef,
    action: &'static ActionDef,
    input: PlanInput<'_>,
    authorize: bool,
    assume_accepted_known: bool,
) -> Result<std::result::Result<AtomicPlan, String>> {
    if action.persist != PersistKind::DataLayer {
        return Ok(Err("the action is manual".into()));
    }
    let hard_destroy = action.kind == ActionKind::Destroy && !action.soft;
    if hard_destroy {
        // Cascades read the record's related records, and destroy them, before it goes.
        if !action.cascade_destroy.is_empty() {
            return Ok(Err("it cascades to related records".into()));
        }
        let deletes_related = resource
            .relationships
            .iter()
            .any(|rel| rel.kind != RelKind::BelongsTo && rel.on_delete != OnDelete::Nothing);
        if deletes_related {
            return Ok(Err(
                "its relationships act on related records when it's deleted".into(),
            ));
        }
    }
    let PlanInput {
        actor,
        authorization_actor,
        tenant,
        mut sets,
        unchanged,
        arguments,
        expected_versions,
        collect_hooks,
        can_raise,
        filter_optimistic_locks,
    } = input;

    // Fast structural pass before invoking any `SetAttributeFn` or `Custom::atomic`
    // callback so statically non-atomic actions fail with zero callback side effects.
    for change in action.changes {
        match change {
            Change::BeforeAction(_) => return Ok(Err("it has a before_action hook".into())),
            Change::ManageRelationship { .. } => return Ok(Err("it manages relationships".into())),
            Change::Func(_) => return Ok(Err("it has a change function".into())),
            Change::AtomicUpdate { field, expr } if atomic_from_expr(expr, arguments).is_none() => {
                return Ok(Err(format!(
                    "its update of `{field}` can't run in the data layer"
                )));
            }
            _ => {}
        }
    }
    for validation in action.validations {
        if matches!(validation, Validation::Func(_)) {
            return Ok(Err("it has a validation function".into()));
        }
    }

    let mut guards = Guards::default();
    let locks: Vec<&'static str> = action.optimistic_locks().collect();
    let is_lock = |name: &str| locks.contains(&name);
    let updated_at = resource.timestamps.map(|(_, updated_at)| updated_at);
    // The lock versions and `updated_at` are the plan's to set, from the stored record.
    sets.retain(|name, _| !is_lock(name) && Some(name.as_str()) != updated_at);
    validate_given(resource, &mut sets)?;

    let mut update = AtomicUpdate::default();
    for (name, value) in sets {
        update.set(name, AtomicExpr::Value(value));
    }
    let mut after_actions = Vec::new();
    let mut after_transactions = Vec::new();

    for change in action.changes {
        match change {
            // The lock version moves below, after the conditions.
            Change::OptimisticLock { .. } => {}
            Change::SetAttribute { field, value } => {
                update.set(*field, AtomicExpr::value(Value::from(*value)))
            }
            Change::SetAttributeFn { field, value } => {
                update.set(*field, AtomicExpr::Value(value()))
            }
            Change::SetNewAttribute { field, value } => {
                let current = update.value_of(field);
                update.set(
                    *field,
                    AtomicExpr::Coalesce(vec![current, AtomicExpr::value(Value::from(*value))]),
                );
            }
            Change::SetNewAttributeFn { field, value } => {
                let current = update.value_of(field);
                update.set(
                    *field,
                    AtomicExpr::Coalesce(vec![current, AtomicExpr::Value(value())]),
                );
            }
            Change::RelateActor { field } => {
                let actor = actor.ok_or(Error::Forbidden)?;
                update.set(
                    *field,
                    AtomicExpr::value(crate::pipeline::relate_actor_value(resource, field, actor)?),
                );
            }
            Change::SetFromArgument { field, argument } => {
                if let Some(value) = arguments.get(*argument) {
                    update.set(*field, AtomicExpr::Value(value.clone()));
                }
            }
            Change::AfterAction(hook) => {
                if collect_hooks {
                    after_actions.push(Box::new(*hook) as DynamicAfterActionHook);
                }
            }
            Change::AfterTransaction(hook) => {
                if collect_hooks {
                    after_transactions.push(Box::new(*hook) as DynamicAfterTransactionHook);
                }
            }
            Change::AtomicUpdate { field, expr } => match atomic_from_expr(expr, arguments) {
                Some(expr) => update.set(*field, expr),
                None => {
                    return Ok(Err(format!(
                        "its update of `{field}` can't run in the data layer"
                    )));
                }
            },
            Change::BeforeAction(_) => return Ok(Err("it has a before_action hook".into())),
            Change::ManageRelationship { .. } => return Ok(Err("it manages relationships".into())),
            Change::Func(_) => return Ok(Err("it has a change function".into())),
            Change::Custom(custom) => {
                let context = AtomicContext {
                    resource,
                    action,
                    actor,
                    tenant,
                    arguments,
                    update: &update,
                };
                match custom.atomic(&context) {
                    Atomic::Atomic { set, conditions } => {
                        for (field, expr) in set {
                            update.set(field, expr);
                        }
                        update.conditions.extend(conditions);
                    }
                    Atomic::NotAtomic(reason) => return Ok(Err(reason)),
                }
            }
        }
    }

    // Values the changes set outright are checked now, as those the input sets were.
    let mut known: FieldMap = update
        .set
        .iter()
        .filter_map(|(name, expr)| expr.known().map(|value| (name.clone(), value.clone())))
        .collect();
    validate_given(resource, &mut known)?;
    for (name, value) in known {
        update.set(name, AtomicExpr::Value(value));
    }

    // The write policies, against the record as stored, as Ash authorizes an atomic update.
    // Policies no record passes refuse it once its validations have passed on what it
    // sets, as Ash validates a changeset's input before authorizing it.
    let allowed = if authorize {
        write_filter(resource, action, authorization_actor)?
    } else {
        Filter::True
    };
    if !matches!(allowed, Filter::True | Filter::False) {
        if can_raise {
            update.conditions.push(AtomicCondition::failing_with(
                AtomicExpr::not_true(AtomicExpr::Filter(allowed.clone())),
                || Error::Forbidden,
            ));
        } else {
            guards.policy = Some(allowed.clone());
        }
    }

    let mut failed = Vec::new();
    for validation in action.validations {
        let field = match validation {
            Validation::Present { field }
            | Validation::StringLength { field, .. }
            | Validation::OneOf { field, .. }
            | Validation::Numericality { field, .. } => *field,
            Validation::Func(_) => return Ok(Err("it has a validation function".into())),
            Validation::Custom(custom) => {
                let context = AtomicContext {
                    resource,
                    action,
                    actor,
                    tenant,
                    arguments,
                    update: &update,
                };
                match custom.atomic(&context) {
                    Atomic::Atomic { set, conditions } => {
                        for (field, expr) in set {
                            update.set(field, expr);
                        }
                        update.conditions.extend(conditions);
                    }
                    Atomic::NotAtomic(reason) => return Ok(Err(reason)),
                }
                continue;
            }
        };
        let context = AtomicContext {
            resource,
            action,
            actor,
            tenant,
            arguments,
            update: &update,
        };
        let value = context.value_of(field);
        let known = match value.known() {
            Some(value) => Some(value),
            None if matches!(&value, AtomicExpr::Field(name) if name == field) => {
                unchanged.and_then(|given| given.get(field))
            }
            None => None,
        };
        match known {
            // The value it'll hold is known: check it now, every one, as Ash reports
            // every validation a changeset fails.
            Some(value) => {
                if let Err(error) = check_builtin_validation(validation, Some(value)) {
                    failed.push(error);
                }
            }
            None if assume_accepted_known
                && matches!(&value, AtomicExpr::Field(name) if name == field)
                && action.accept.contains(&field) => {}
            None => update
                .conditions
                .extend(builtin_conditions(resource, validation, value)),
        }
    }
    Error::collect(failed)?;

    if allowed == Filter::False {
        return Err(Error::Forbidden);
    }

    if let Some((id, expected)) = expected_versions {
        for (version, expected) in expected {
            if can_raise && !filter_optimistic_locks {
                let (resource_name, id) = (resource.name, id.clone());
                let expected_expr = match expected {
                    Some(n) => AtomicExpr::value(n),
                    None => AtomicExpr::Value(Value::Null),
                };
                update.conditions.push(AtomicCondition::failing_with(
                    AtomicExpr::DistinctFrom(
                        Box::new(AtomicExpr::field(version)),
                        Box::new(expected_expr),
                    ),
                    move || Error::StaleRecord {
                        resource: resource_name,
                        id: id.clone(),
                    },
                ));
            } else {
                guards.versions.push((version, expected));
            }
        }
    }

    // A data layer that can't raise in its statement can't check what fails there, as
    // Ash's validations aren't atomic on a data layer without `expr_error`.
    if !can_raise && !update.conditions.is_empty() {
        return Ok(Err("its validations check the stored record, which the data layer can't raise errors from in its statement".into()));
    }

    if hard_destroy {
        // Nothing to set: the conditions decide whether it deletes.
        update.set.clear();
        return Ok(Ok(AtomicPlan {
            update,
            guards,
            after_actions,
            after_transactions,
        }));
    }

    for &version in &locks {
        let current =
            AtomicExpr::Coalesce(vec![AtomicExpr::field(version), AtomicExpr::value(0i64)]);
        let bumped = AtomicExpr::Add(Box::new(current), Box::new(AtomicExpr::value(1i64)));
        update.set(version, bumped);
    }

    // `updated_at` moves only when a value does, as Ash's update timestamp.
    if let Some(updated_at) = updated_at {
        let changed: Vec<AtomicExpr> = update
            .set
            .iter()
            .filter(|(name, _)| !is_lock(name))
            .map(|(name, expr)| {
                AtomicExpr::DistinctFrom(
                    Box::new(AtomicExpr::field(name.clone())),
                    Box::new(expr.clone()),
                )
            })
            .collect();
        if !changed.is_empty() {
            let now = Value::String(crate::types::UtcDateTimeUsec::now().as_str().to_string());
            update.set(
                updated_at,
                AtomicExpr::If {
                    condition: Box::new(AtomicExpr::Or(changed)),
                    then: Box::new(AtomicExpr::Value(now)),
                    otherwise: Box::new(AtomicExpr::field(updated_at)),
                },
            );
        }
    }

    // An update that sets nothing still checks its conditions and returns the record.
    if update.set.is_empty() {
        let pk = pk_name(resource)?;
        update.set(pk, AtomicExpr::field(pk));
    }

    Ok(Ok(AtomicPlan {
        update,
        guards,
        after_actions,
        after_transactions,
    }))
}

/// When a built-in validation of a value the statement computes fails, as Ash's
/// validations do atomically: a condition for each way it fails, with the error the
/// record-by-record check gives. Nil passes, as it does record by record.
fn builtin_conditions(
    resource: &ResourceDef,
    validation: &Validation,
    value: AtomicExpr,
) -> Vec<AtomicCondition> {
    let text = match &value {
        AtomicExpr::Field(name) => resource
            .attribute(name)
            .is_some_and(|attr| matches!(attr.ty, AttrType::String | AttrType::CiString)),
        _ => false,
    };
    // Each fails with the validation's own error, as Ash describes it.
    let builtin = *validation;
    let condition = move |fails_when: AtomicExpr| {
        AtomicCondition::failing_with(fails_when, move || {
            builtin.error().expect("a built-in validation")
        })
    };
    let boxed = Box::new;
    match validation {
        Validation::Present { .. } => {
            let blank = if text {
                AtomicExpr::Or(vec![
                    AtomicExpr::IsNil(boxed(value.clone())),
                    AtomicExpr::Eq(
                        boxed(AtomicExpr::Trim(boxed(value))),
                        boxed(AtomicExpr::value("")),
                    ),
                ])
            } else {
                AtomicExpr::IsNil(boxed(value))
            };
            vec![condition(blank)]
        }
        Validation::StringLength { min, max, .. } if text => {
            let length = || boxed(AtomicExpr::StringLength(boxed(value.clone())));
            let mut conditions = Vec::new();
            if let Some(min) = min {
                conditions.push(condition(AtomicExpr::Lt(
                    length(),
                    boxed(AtomicExpr::value(*min as i64)),
                )));
            }
            if let Some(max) = max {
                conditions.push(condition(AtomicExpr::Gt(
                    length(),
                    boxed(AtomicExpr::value(*max as i64)),
                )));
            }
            conditions
        }
        Validation::OneOf { allowed, .. } => {
            vec![condition(AtomicExpr::Not(boxed(AtomicExpr::In(
                boxed(value),
                allowed
                    .iter()
                    .map(|v| Value::String((*v).to_string()))
                    .collect(),
            ))))]
        }
        Validation::Numericality { min, max, .. } => {
            let mut conditions = Vec::new();
            if let Some(min) = min {
                conditions.push(condition(AtomicExpr::Lt(
                    boxed(value.clone()),
                    boxed(AtomicExpr::value(*min)),
                )));
            }
            if let Some(max) = max {
                conditions.push(condition(AtomicExpr::Gt(
                    boxed(value.clone()),
                    boxed(AtomicExpr::value(*max)),
                )));
            }
            conditions
        }
        Validation::StringLength { .. } | Validation::Custom(_) | Validation::Func(_) => Vec::new(),
    }
}

/// `expr`, a resource expression, as an atomic one over the record as stored, its
/// arguments' values known: `None` where it calls Rust, which a statement can't.
pub(crate) fn atomic_from_expr(
    expr: &crate::expr::Expr,
    arguments: &FieldMap,
) -> Option<AtomicExpr> {
    use crate::expr::Expr;
    let of = |e: &Expr| atomic_from_expr(e, arguments);
    let both = |a: &Expr, b: &Expr| Some((Box::new(of(a)?), Box::new(of(b)?)));
    Some(match *expr {
        Expr::Field(name) => AtomicExpr::field(name),
        Expr::Arg(name) => AtomicExpr::Value(arguments.get(name).cloned().unwrap_or(Value::Null)),
        Expr::LitInt(n) => AtomicExpr::value(n),
        Expr::LitString(s) => AtomicExpr::value(s.to_string()),
        Expr::LitBool(b) => AtomicExpr::value(b),
        Expr::Null => AtomicExpr::Value(Value::Null),
        Expr::StringLength(name) => AtomicExpr::StringLength(Box::new(AtomicExpr::field(name))),
        Expr::Length(e) => AtomicExpr::StringLength(Box::new(of(e)?)),
        Expr::Lower(e) => AtomicExpr::Lower(Box::new(of(e)?)),
        Expr::Upper(e) => AtomicExpr::Upper(Box::new(of(e)?)),
        Expr::Concat(parts) => {
            AtomicExpr::Concat(parts.iter().map(|e| of(e)).collect::<Option<_>>()?)
        }
        Expr::Coalesce(parts) => {
            AtomicExpr::Coalesce(parts.iter().map(|e| of(e)).collect::<Option<_>>()?)
        }
        Expr::Add(a, b) => {
            let (a, b) = both(a, b)?;
            AtomicExpr::Add(a, b)
        }
        Expr::Sub(a, b) => {
            let (a, b) = both(a, b)?;
            AtomicExpr::Sub(a, b)
        }
        Expr::Mul(a, b) => {
            let (a, b) = both(a, b)?;
            AtomicExpr::Mul(a, b)
        }
        Expr::Div(a, b) => {
            let (a, b) = both(a, b)?;
            AtomicExpr::Div(a, b)
        }
        Expr::Eq(a, b) => {
            let (a, b) = both(a, b)?;
            AtomicExpr::Eq(a, b)
        }
        Expr::Ne(a, b) => {
            let (a, b) = both(a, b)?;
            AtomicExpr::Not(Box::new(AtomicExpr::Eq(a, b)))
        }
        Expr::Gt(a, b) => {
            let (a, b) = both(a, b)?;
            AtomicExpr::Gt(a, b)
        }
        Expr::Lt(a, b) => {
            let (a, b) = both(a, b)?;
            AtomicExpr::Lt(a, b)
        }
        Expr::Gte(a, b) => {
            let (a, b) = both(a, b)?;
            AtomicExpr::Not(Box::new(AtomicExpr::Lt(a, b)))
        }
        Expr::Lte(a, b) => {
            let (a, b) = both(a, b)?;
            AtomicExpr::Not(Box::new(AtomicExpr::Gt(a, b)))
        }
        Expr::IfElse {
            cond,
            then_expr,
            else_expr,
        } => AtomicExpr::If {
            condition: Box::new(of(cond)?),
            then: Box::new(of(then_expr)?),
            otherwise: Box::new(of(else_expr)?),
        },
        Expr::Fragment(_) | Expr::Custom(_) => return None,
    })
}
