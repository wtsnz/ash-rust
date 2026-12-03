//! The one write pipeline. Typed changesets, the dynamic `*_dynamic` functions that
//! GraphQL calls, bulk actions and cascades all prepare, persist and finish their writes
//! here, so they run the same steps in the same order.

use crate::action::{
    ActionDef, ActionKind, DynamicAfterActionHook, DynamicAfterTransactionHook, ManagedRelType,
    PersistKind,
};
use std::sync::Arc;

use crate::context::{Context, Scope};
use crate::data_layer::DataLayer;
use crate::engine::Cascade;
use crate::error::{Error, Result};
use crate::pipeline::{
    action_named, apply_changes_with_context, apply_tenant_to_fields, expect_kind, expect_persist,
    pk_name, prepare_create_fields, prepare_update_fields, run_validations,
    run_validations_with_context, split_input, validate,
};
use crate::policy::authorize_write_with_env;
use crate::resource::ResourceDef;
use crate::value::{FieldMap, Value, required_pk};
use crate::{RawRecord, View};

use super::managed::{ManagedRelationshipSpec, extract_managed_relationships};
use crate::engine::atomic::{
    AtomicDecision, AtomicPlan, AtomicScope, PlanInput, decide_atomic, expected_versions_of,
    requires_atomic, run_atomic_destroy, run_atomic_update,
};

/// Hook running before persistence with mutable access to the changeset.
pub type DynamicChangesetHook =
    Box<dyn FnOnce(&mut DynamicChangeset) -> Result<()> + Send + 'static>;

/// A prepared write to any resource, in fields rather than a typed record. Building one
/// runs the action's accept list, changes and validations and checks field policies;
/// [`commit`](Self::commit) runs its before-action hooks, authorizes, persists, and then
/// runs after-action hooks and notifies.
pub struct DynamicChangeset {
    resource: &'static ResourceDef,
    action: &'static ActionDef,
    fields: FieldMap,
    /// Caller-supplied accepted/forced attributes, kept so `atomic_plan` can validate
    /// unchanged accepted fields upfront without writing them back over newer stored rows.
    accepted: FieldMap,
    arguments: FieldMap,
    scope: Arc<Scope>,
    pub metadata: FieldMap,
    existing: Option<FieldMap>,
    upsert: Option<(&'static str, Vec<String>)>,
    before_actions: Vec<DynamicChangesetHook>,
    after_actions: Vec<DynamicAfterActionHook>,
    after_transactions: Vec<DynamicAfterTransactionHook>,
    managed_relationships: Vec<ManagedRelationshipSpec>,
}

impl DynamicChangeset {
    fn new(
        scope: Arc<Scope>,
        resource: &'static ResourceDef,
        action: &'static ActionDef,
        fields: FieldMap,
        arguments: FieldMap,
        existing: Option<FieldMap>,
    ) -> Self {
        Self {
            resource,
            action,
            fields,
            accepted: FieldMap::new(),
            arguments,
            scope,
            metadata: FieldMap::new(),
            existing,
            upsert: None,
            before_actions: Vec::new(),
            after_actions: Vec::new(),
            after_transactions: Vec::new(),
            managed_relationships: Vec::new(),
        }
    }

    pub fn tenant(&self) -> Option<&str> {
        self.scope.tenant()
    }

    fn require_scope<D>(&self, ctx: &Context<D>) -> Result<()> {
        if Arc::ptr_eq(&self.scope, &ctx.scope) {
            Ok(())
        } else {
            Err(Error::Invalid(
                "changeset belongs to a different request scope".into(),
            ))
        }
    }

    /// Runs the action's changes, keeping the hooks they register.
    fn apply_changes<D>(&mut self, ctx: &Context<D>) -> Result<()> {
        let mut before_actions = Vec::new();
        apply_changes_with_context(
            self.resource,
            &mut self.fields,
            self.action,
            ctx.actor(),
            ctx.tenant(),
            ctx.metadata(),
            &self.arguments,
            &mut before_actions,
            &mut self.after_actions,
            &mut self.after_transactions,
        )?;
        for hook in before_actions {
            self.before_actions
                .push(Box::new(move |cs: &mut DynamicChangeset| {
                    hook(&mut cs.fields)
                }));
        }
        Ok(())
    }

    fn run_validations<D>(&self, ctx: &Context<D>) -> Result<()> {
        run_validations_with_context(
            self.resource,
            self.action,
            self.existing.as_ref(),
            &self.fields,
            ctx.actor(),
            ctx.tenant(),
            ctx.metadata(),
            &self.arguments,
        )
    }

    fn with_context<D>(mut self, ctx: &Context<D>) -> Self {
        self.metadata = ctx.metadata().clone();
        self.managed_relationships =
            extract_managed_relationships(self.resource, self.action, &self.arguments);
        self
    }

    /// A create through `action`, with `input` split into accepted attributes and
    /// arguments.
    pub fn for_create<D>(
        ctx: &Context<D>,
        resource: &'static ResourceDef,
        action: &'static ActionDef,
        input: FieldMap,
    ) -> Result<Self> {
        Self::for_create_forcing(ctx, resource, action, input, FieldMap::new())
    }

    /// [`for_create`](Self::for_create) with `forced` attributes set whether or not the
    /// action accepts them, as Ash's `force_change_attribute` does. Managed
    /// relationships force the keys that link a record to its parent.
    pub(crate) fn for_create_forcing<D>(
        ctx: &Context<D>,
        resource: &'static ResourceDef,
        action: &'static ActionDef,
        input: FieldMap,
        forced: FieldMap,
    ) -> Result<Self> {
        expect_kind(action, ActionKind::Create)?;
        let (mut fields, arguments) = split_input(resource, action, input)?;
        fields.extend(forced);
        prepare_create_fields(resource, &mut fields);
        let mut changeset = Self::new(
            Arc::clone(&ctx.scope),
            resource,
            action,
            fields,
            arguments,
            None,
        );
        changeset.apply_changes(ctx)?;
        apply_tenant_to_fields(resource, &mut changeset.fields, ctx.tenant(), true)?;
        changeset.run_validations(ctx)?;
        validate(resource, &mut changeset.fields)?;
        Ok(changeset.with_context(ctx))
    }

    /// What's wrong with `input` to `action`, as a form validating it before it's
    /// submitted finds: every validation it fails, every argument or attribute it needs
    /// and lacks, every value of the wrong type. A create is checked from nothing, an
    /// update or destroy against `existing`. Nothing is written, nor authorized, and keys
    /// the action doesn't take are left out, as AshTypescript's `validate_action`
    /// validates a form.
    pub fn problems<D>(
        ctx: &Context<D>,
        resource: &'static ResourceDef,
        action: &'static ActionDef,
        existing: Option<FieldMap>,
        input: FieldMap,
    ) -> Vec<Error> {
        let mut accepted = FieldMap::new();
        let mut arguments = FieldMap::new();
        for (name, mut value) in input {
            if action.accept.contains(&name.as_str()) {
                if let Some(attribute) = resource.attribute(&name) {
                    crate::pipeline::cast_text(attribute.ty, &mut value);
                }
                accepted.insert(name, value);
            } else if let Some(arg) = action.arguments.iter().find(|arg| arg.name == name) {
                crate::pipeline::cast_text(arg.ty, &mut value);
                arguments.insert(name, value);
            }
        }
        crate::action::apply_argument_defaults(action.arguments, &mut arguments);
        let mut problems: Vec<Error> = action
            .arguments
            .iter()
            .filter(|arg| !arg.allow_nil && arguments.get(arg.name).is_none_or(Value::is_null))
            .map(|arg| Error::Missing {
                field: arg.name.to_string(),
            })
            .collect();
        let creating = existing.is_none();
        let fields = match &existing {
            Some(existing) => {
                let mut fields = existing.clone();
                fields.extend(accepted.clone());
                prepare_update_fields(resource, action, existing, &mut fields);
                fields
            }
            None => {
                let mut fields = accepted.clone();
                prepare_create_fields(resource, &mut fields);
                fields
            }
        };
        let mut changeset = Self::new(
            Arc::clone(&ctx.scope),
            resource,
            action,
            fields,
            arguments,
            existing,
        );
        if let Err(error) = changeset.apply_changes(ctx) {
            problems.push(error);
            return problems;
        }
        let _ = apply_tenant_to_fields(resource, &mut changeset.fields, ctx.tenant(), creating);
        if let Err(error) = changeset.run_validations(ctx) {
            problems.extend(error.into_each());
        }
        if action.kind != ActionKind::Destroy {
            for attribute in resource.attributes {
                match changeset.fields.get(attribute.name) {
                    None | Some(Value::Null)
                        if attribute.allow_nil
                            || attribute.assigned_on_insert()
                            || !(creating || accepted.contains_key(attribute.name)) => {}
                    None | Some(Value::Null) => problems.push(Error::Missing {
                        field: attribute.name.to_string(),
                    }),
                    Some(value) => {
                        if let Err(error) = crate::pipeline::check_type(attribute, value) {
                            problems.push(error);
                        }
                    }
                }
            }
        }
        problems
    }

    /// An update of `existing` through `action`.
    pub fn for_update<D: DataLayer>(
        ctx: &Context<D>,
        resource: &'static ResourceDef,
        action: &'static ActionDef,
        existing: FieldMap,
        input: FieldMap,
    ) -> Result<Self> {
        Self::for_update_forcing(ctx, resource, action, existing, input, FieldMap::new())
    }

    /// [`for_update`](Self::for_update) with `forced` attributes set whether or not the
    /// action accepts them. See [`for_create_forcing`](Self::for_create_forcing).
    pub(crate) fn for_update_forcing<D: DataLayer>(
        ctx: &Context<D>,
        resource: &'static ResourceDef,
        action: &'static ActionDef,
        existing: FieldMap,
        input: FieldMap,
        forced: FieldMap,
    ) -> Result<Self> {
        expect_kind(action, ActionKind::Update)?;
        let (accepted, arguments) = split_input(resource, action, input)?;
        let mut given = accepted.clone();
        given.extend(forced);
        if requires_atomic(action) {
            let expected_versions = expected_versions_of(resource, action, &existing)?;
            decide_atomic(
                ctx,
                resource,
                action,
                AtomicScope::preflight(false),
                PlanInput::for_ctx(ctx, resource, given.clone(), &arguments)
                    .with_expected_versions(expected_versions),
            )?;
        }
        let mut fields = existing.clone();
        fields.extend(given.clone());
        prepare_update_fields(resource, action, &existing, &mut fields);
        let mut changeset = Self::new(
            Arc::clone(&ctx.scope),
            resource,
            action,
            fields,
            arguments,
            Some(existing),
        );
        changeset.accepted = given;
        changeset.apply_changes(ctx)?;
        apply_tenant_to_fields(resource, &mut changeset.fields, ctx.tenant(), false)?;
        changeset.run_validations(ctx)?;
        // An update writes only what it changes, over the stored row, so an attribute the
        // record in hand lacks (one a field policy hid from its reader) stays as stored.
        crate::pipeline::validate_given(resource, &mut changeset.fields)?;
        // Field policies govern what's read, not what's written, as in Ash: writes are the
        // action's policies' to authorize. A field the actor may not read is not written
        // back, though: a typed record read by that actor holds a redacted null there, not
        // the stored value.
        let existing = changeset.existing.as_ref();
        let fp_env = crate::TemplateEnv::empty()
            .with_actor(ctx.authorization_actor())
            .with_tenant(ctx.tenant())
            .with_context(ctx.metadata());
        for fp in resource.field_policies {
            if !accepted.contains_key(fp.field)
                && !crate::policy::eval_policy_effects_with_env(
                    resource, fp.checks, &fp_env, existing,
                )?
            {
                changeset.fields.remove(fp.field);
            }
        }
        Ok(changeset.with_context(ctx))
    }

    /// A destroy of `existing` through `action`.
    pub fn for_destroy<D: DataLayer>(
        ctx: &Context<D>,
        resource: &'static ResourceDef,
        action: &'static ActionDef,
        existing: FieldMap,
    ) -> Result<Self> {
        Self::for_destroy_with(ctx, resource, action, existing, FieldMap::new())
    }

    /// [`for_destroy`](Self::for_destroy) with `input`: the action's arguments, and the
    /// attributes it accepts, which a soft destroy writes.
    pub fn for_destroy_with<D: DataLayer>(
        ctx: &Context<D>,
        resource: &'static ResourceDef,
        action: &'static ActionDef,
        existing: FieldMap,
        input: FieldMap,
    ) -> Result<Self> {
        expect_kind(action, ActionKind::Destroy)?;
        let (accepted, arguments) = crate::pipeline::split_input(resource, action, input)?;
        if requires_atomic(action) {
            let expected_versions = expected_versions_of(resource, action, &existing)?;
            decide_atomic(
                ctx,
                resource,
                action,
                AtomicScope::preflight(false),
                PlanInput::for_ctx(ctx, resource, accepted.clone(), &arguments)
                    .with_expected_versions(expected_versions),
            )?;
        }
        let mut fields = existing.clone();
        fields.extend(accepted.clone());
        let mut changeset = Self::new(
            Arc::clone(&ctx.scope),
            resource,
            action,
            fields,
            arguments,
            Some(existing),
        );
        changeset.accepted = accepted;
        changeset.apply_changes(ctx)?;
        changeset.run_validations(ctx)?;
        Ok(changeset.with_context(ctx))
    }

    /// [`for_create`](Self::for_create) through the action named `action`.
    pub fn for_create_named<D>(
        ctx: &Context<D>,
        resource: &'static ResourceDef,
        action: &str,
        input: FieldMap,
    ) -> Result<Self> {
        Self::for_create(ctx, resource, action_named(resource, action)?, input)
    }

    /// The record a create would store, without a context or data layer: the primary
    /// key, defaults and timestamps, and the action's changes and validations, but no
    /// policies, tenant or managed relationships.
    pub fn apply_create(
        resource: &'static ResourceDef,
        action: &'static ActionDef,
        input: FieldMap,
    ) -> Result<FieldMap> {
        expect_kind(action, ActionKind::Create)?;
        let (mut fields, arguments) = split_input(resource, action, input)?;
        prepare_create_fields(resource, &mut fields);
        crate::pipeline::apply_changes(resource, &mut fields, action, None, &arguments)?;
        validate(resource, &mut fields)?;
        run_validations(resource, action, None, &fields, &arguments)?;
        Ok(fields)
    }

    /// The record an update would store, without a context or data layer. See
    /// [`apply_create`](Self::apply_create) for what it leaves out.
    pub fn apply_update(
        resource: &'static ResourceDef,
        action: &'static ActionDef,
        existing: FieldMap,
        input: FieldMap,
    ) -> Result<FieldMap> {
        expect_kind(action, ActionKind::Update)?;
        let (accepted, arguments) = split_input(resource, action, input)?;
        let mut fields = existing.clone();
        fields.extend(accepted);
        prepare_update_fields(resource, action, &existing, &mut fields);
        crate::pipeline::apply_changes(resource, &mut fields, action, None, &arguments)?;
        validate(resource, &mut fields)?;
        run_validations(resource, action, Some(&existing), &fields, &arguments)?;
        Ok(fields)
    }

    pub fn resource(&self) -> &'static ResourceDef {
        self.resource
    }

    pub fn action(&self) -> &'static ActionDef {
        self.action
    }

    pub fn attributes(&self) -> &FieldMap {
        &self.fields
    }

    pub fn attributes_mut(&mut self) -> &mut FieldMap {
        &mut self.fields
    }

    pub fn arguments(&self) -> &FieldMap {
        &self.arguments
    }

    /// The record being updated or destroyed, as it was.
    pub fn existing(&self) -> Option<&FieldMap> {
        self.existing.as_ref()
    }

    pub fn managed_relationships(&self) -> &[ManagedRelationshipSpec] {
        &self.managed_relationships
    }

    pub fn with_upsert(mut self, identity: &'static str, update_fields: &[&str]) -> Self {
        self.upsert = Some((
            identity,
            update_fields.iter().map(|s| s.to_string()).collect(),
        ));
        self
    }

    /// Runs `hook` immediately before persistence. It may change the attributes, or
    /// return an error to abort the write.
    pub fn before_action<F>(mut self, hook: F) -> Self
    where
        F: FnOnce(&mut DynamicChangeset) -> Result<()> + Send + 'static,
    {
        self.before_actions.push(Box::new(hook));
        self
    }

    /// Runs `hook` on the stored record immediately after persistence.
    pub fn after_action<F>(mut self, hook: F) -> Self
    where
        F: FnOnce(&mut RawRecord) -> Result<()> + Send + 'static,
    {
        self.after_actions.push(Box::new(hook));
        self
    }

    /// Runs `hook` with the write's outcome once it has finished.
    pub fn after_transaction<F>(mut self, hook: F) -> Self
    where
        F: FnOnce(std::result::Result<&View, &Error>) + Send + 'static,
    {
        self.after_transactions.push(Box::new(hook));
        self
    }

    /// Manages a relationship's records alongside this write.
    pub fn manage_relationship(
        mut self,
        relationship: &'static str,
        inputs: Vec<FieldMap>,
        rel_type: ManagedRelType,
    ) -> Self {
        self.managed_relationships.push(ManagedRelationshipSpec {
            relationship,
            rel_type,
            inputs,
        });
        self
    }

    /// An empty changeset in this one's place, so a hook can take it by value.
    pub(crate) fn take(&mut self) -> Self {
        let empty = Self::new(
            Arc::clone(&self.scope),
            self.resource,
            self.action,
            FieldMap::new(),
            FieldMap::new(),
            None,
        );
        std::mem::replace(self, empty)
    }

    /// Checks the actor may run the action on this record: the record as it was for an
    /// update or destroy, as in Ash, or the new record for a create.
    pub(crate) fn authorize<D>(&self, ctx: &Context<D>) -> Result<()> {
        let record = self.existing.as_ref().unwrap_or(&self.fields);
        let env = crate::TemplateEnv::empty()
            .with_actor(ctx.authorization_actor())
            .with_tenant(ctx.tenant())
            .with_context(ctx.metadata())
            .with_arguments(&self.arguments)
            .with_argument_defs(self.action.arguments);
        authorize_write_with_env(self.resource, self.action, &env, Some(record))
    }

    /// Persists the write and finishes it.
    pub async fn commit<D: DataLayer>(self, ctx: &Context<D>) -> Result<View> {
        self.commit_within(ctx, &Cascade::new(true)).await
    }

    /// Internal relationship keys must survive reader-specific field projection.
    pub(crate) async fn commit_related<D: DataLayer>(
        mut self,
        ctx: &Context<D>,
    ) -> Result<FieldMap> {
        let stored = Arc::new(std::sync::Mutex::new(FieldMap::new()));
        let capture = Arc::clone(&stored);
        self.after_actions.push(Box::new(move |raw| {
            *capture.lock().unwrap() = raw.fields().clone();
            Ok(())
        }));
        self.commit(ctx).await?;
        let fields = std::mem::take(&mut *stored.lock().unwrap());
        Ok(fields)
    }

    /// [`commit`](Self::commit) inside a destroy `cascade`, which decides whether it
    /// notifies.
    ///
    /// Boxed as `Send`: a managed relationship commits actions of its own, and the cycle
    /// would otherwise hide whether the future is.
    pub(crate) fn commit_within<'a, D: DataLayer>(
        mut self,
        ctx: &'a Context<D>,
        cascade: &'a Cascade,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<View>> + Send + 'a>> {
        Box::pin(async move {
            self.require_scope(ctx)?;
            // Decide atomicity before taking or running any hooks or opening a
            // transaction: a MustBeAtomic failure must have zero side effects, and other
            // planning errors (validation/authorization) avoid opening an empty transaction.
            let plan = match self.atomic_plan(ctx) {
                Ok(plan) => plan,
                Err(err @ Error::MustBeAtomic { .. }) => return Err(err),
                Err(err) => {
                    for hook in std::mem::take(&mut self.after_transactions) {
                        hook(Err(&err));
                    }
                    return Err(err);
                }
            };
            let after_transactions = std::mem::take(&mut self.after_transactions);
            let beyond = self.writes_beyond_record();
            let work = move |ctx: Context<D>| async move {
                if let Some(plan) = plan {
                    return self.persist_atomically(&ctx, plan, cascade).await;
                }
                let id = self.prepare(&ctx).await?;
                let stored = self.persist(&ctx, id.clone(), cascade).await?;
                self.finish(&ctx, id, stored, cascade.notify).await
            };
            // An action writing more than its own row writes in one transaction, as Ash runs
            // an action in one: a managed relationship that fails takes the record and every
            // related write before it with it. A lone statement is atomic as it is.
            let result = if beyond {
                ctx.atomically(work).await
            } else {
                work(ctx.clone()).await
            };
            for hook in after_transactions {
                hook(result.as_ref());
            }
            result
        })
    }

    /// Whether the action may write rows besides its own: related records it manages, or
    /// those a destroy cascades to.
    fn writes_beyond_record(&self) -> bool {
        !self.managed_relationships.is_empty()
            || (self.action.kind == ActionKind::Destroy
                && crate::engine::cascades(self.resource, self.action))
    }

    /// The update of the record in hand as one statement, as Ash upgrades an update of a
    /// record to an atomic one: what this changeset changes, with the action's changes as
    /// expressions and its validations, policies and lock version as conditions. A soft
    /// destroy is an update here, as in Ash; a hard destroy of a record in hand isn't
    /// upgraded, as in Ash. `None` when it runs record by record (`require_atomic false`,
    /// non-atomic data layer, create, or hard destroy); `Err(Error::MustBeAtomic)` when
    /// it requires atomic execution on an atomic-capable data layer and cannot run
    /// atomically.
    pub(crate) fn atomic_plan<D: DataLayer>(&self, ctx: &Context<D>) -> Result<Option<AtomicPlan>> {
        self.atomic_plan_with(ctx, false)
    }

    /// [`atomic_plan`](Self::atomic_plan) for `bulk_update`, enforcing optimistic locks
    /// via `WHERE` guards so stale rows do not raise and abort a Postgres batch transaction.
    pub(crate) fn atomic_plan_for_bulk<D: DataLayer>(
        &self,
        ctx: &Context<D>,
    ) -> Result<Option<AtomicPlan>> {
        self.atomic_plan_with(ctx, true)
    }

    fn atomic_plan_with<D: DataLayer>(
        &self,
        ctx: &Context<D>,
        filter_optimistic_locks: bool,
    ) -> Result<Option<AtomicPlan>> {
        let Some(existing) = self.existing.as_ref() else {
            return Ok(None);
        };
        let expected_versions = expected_versions_of(self.resource, self.action, existing)?;
        let mut input = PlanInput::for_ctx(
            ctx,
            self.resource,
            self.changes(self.fields.clone()),
            &self.arguments,
        )
        .with_unchanged(&self.accepted)
        .with_expected_versions(expected_versions);
        if filter_optimistic_locks {
            input = input.filter_optimistic_locks();
        }
        match decide_atomic(
            ctx,
            self.resource,
            self.action,
            AtomicScope::ByRecord {
                has_before_actions: !self.before_actions.is_empty(),
                has_managed_relationships: !self.managed_relationships.is_empty(),
            },
            input,
        )? {
            AtomicDecision::RunAtomic(plan) => Ok(Some(*plan)),
            AtomicDecision::Fallback => Ok(None),
        }
    }

    /// Runs `plan` against the record in hand. No row means it changed (or went) since it
    /// was read: [`Error::StaleRecord`], as in Ash. A soft destroy archives its children
    /// after, as one run record by record does.
    async fn persist_atomically<D: DataLayer>(
        &mut self,
        ctx: &Context<D>,
        plan: AtomicPlan,
        cascade: &Cascade,
    ) -> Result<View> {
        let existing = self.existing.as_ref().ok_or(Error::NotFound)?;
        let id = required_pk(existing, pk_name(self.resource)?)?;
        let destroy = self.action.kind == ActionKind::Destroy;
        let stored = if destroy && !cascade.enter(self.resource, id.clone()) {
            // Already being destroyed further up a cascade.
            existing.clone()
        } else {
            let guards = plan.guards.filter();
            let stored = match run_atomic_update(
                ctx,
                self.resource,
                self.action,
                id.clone(),
                &plan.update,
                guards.as_ref(),
                None,
            )
            .await?
            {
                Some(stored) => stored,
                None => {
                    return Err(plan
                        .guards
                        .unchanged(ctx, self.resource, self.action, id, None, true)
                        .await);
                }
            };
            if destroy {
                crate::engine::cascade_destroy_related(
                    ctx,
                    self.resource,
                    self.action,
                    id.clone(),
                    &stored,
                    cascade,
                )
                .await?;
            }
            stored
        };
        self.after_actions.extend(plan.after_actions);
        self.finish(ctx, id, stored, cascade.notify).await
    }

    /// An update or destroy of record `id`, by id, as one statement: no read first. A
    /// hard destroy deletes it, returning what it held; a soft destroy updates it and
    /// archives its children after, within `scope` when given. No row means no such
    /// record the context may see: [`Error::NotFound`].
    pub(crate) async fn commit_atomic_by_id<D: DataLayer>(
        ctx: &Context<D>,
        resource: &'static ResourceDef,
        action: &'static ActionDef,
        id: Value,
        arguments: FieldMap,
        mut plan: AtomicPlan,
        scope: Option<crate::filter::Filter>,
    ) -> Result<View> {
        let mut changeset = Self::new(
            Arc::clone(&ctx.scope),
            resource,
            action,
            FieldMap::new(),
            arguments,
            None,
        );
        changeset.after_actions = std::mem::take(&mut plan.after_actions);
        let guards = plan.guards.filter();
        let guarding = plan.guards.clone();
        let result = async {
            let stored = match action.kind {
                ActionKind::Destroy if !action.soft => {
                    let destroyed = run_atomic_destroy(
                        ctx,
                        resource,
                        action,
                        id.clone(),
                        &plan.update.conditions,
                        scope.as_ref(),
                    )
                    .await?
                    .ok_or(Error::NotFound)?;
                    // The record a destroy's notification carries, as one read first does.
                    changeset.existing = Some(destroyed.clone());
                    destroyed
                }
                ActionKind::Destroy => {
                    let cascade = Cascade::new(true);
                    cascade.enter(resource, id.clone());
                    let stored = match run_atomic_update(
                        ctx,
                        resource,
                        action,
                        id.clone(),
                        &plan.update,
                        guards.as_ref(),
                        scope.as_ref(),
                    )
                    .await?
                    {
                        Some(stored) => stored,
                        None => {
                            return Err(guarding
                                .unchanged(ctx, resource, action, id, scope.as_ref(), false)
                                .await);
                        }
                    };
                    crate::engine::cascade_destroy_related(
                        ctx,
                        resource,
                        action,
                        id.clone(),
                        &stored,
                        &cascade,
                    )
                    .await?;
                    stored
                }
                _ => match run_atomic_update(
                    ctx,
                    resource,
                    action,
                    id.clone(),
                    &plan.update,
                    guards.as_ref(),
                    scope.as_ref(),
                )
                .await?
                {
                    Some(stored) => stored,
                    None => {
                        return Err(guarding
                            .unchanged(ctx, resource, action, id, scope.as_ref(), false)
                            .await);
                    }
                },
            };
            changeset.finish(ctx, id, stored, true).await
        }
        .await;
        for hook in plan.after_transactions {
            hook(result.as_ref());
        }
        result
    }

    /// Takes the after-transaction hooks, for a caller that runs them itself.
    pub(crate) fn take_after_transactions(&mut self) -> Vec<DynamicAfterTransactionHook> {
        std::mem::take(&mut self.after_transactions)
    }

    /// Everything before persistence: before-action hooks, validations again, the
    /// write policy, managed `belongs_to` records, and the tenant. Returns the record's
    /// primary key.
    pub(crate) async fn prepare<D: DataLayer>(&mut self, ctx: &Context<D>) -> Result<Value> {
        self.require_scope(ctx)?;
        for hook in std::mem::take(&mut self.before_actions) {
            hook(self)?;
        }
        self.run_validations(ctx)?;
        if self.action.kind != ActionKind::Destroy {
            validate(self.resource, &mut self.fields)?;
        }
        expect_persist(self.action, PersistKind::DataLayer)?;
        self.authorize(ctx)?;
        self.validate_managed_inputs()?;
        self.attach_belongs_to(ctx).await?;
        apply_tenant_to_fields(
            self.resource,
            &mut self.fields,
            ctx.tenant(),
            self.action.kind == ActionKind::Create,
        )?;
        // A new record's key may be the data layer's to assign.
        if self.action.kind == ActionKind::Create {
            crate::pipeline::new_pk(self.resource, &self.fields)
        } else {
            required_pk(&self.fields, pk_name(self.resource)?)
        }
    }

    /// Checks each managed record against its own create or update action before
    /// anything is written.
    fn validate_managed_inputs(&self) -> Result<()> {
        for managed in &self.managed_relationships {
            let Some(rel) = self.resource.relationship(managed.relationship) else {
                continue;
            };
            let dest_def = (rel.destination)();
            let child_pk = pk_name(dest_def)?;
            if rel.kind == crate::resource::RelKind::BelongsTo && managed.inputs.len() > 1 {
                return Err(Error::Invalid(
                    "belongs_to accepts one related record".into(),
                ));
            }
            for child_fields in &managed.inputs {
                // A supplied destination id reads a record; it runs no create/update action.
                if child_fields.contains_key(child_pk)
                    && matches!(
                        rel.kind,
                        crate::resource::RelKind::BelongsTo | crate::resource::RelKind::ManyToMany
                    )
                {
                    continue;
                }

                let is_update = child_fields.contains_key(child_pk)
                    && managed.rel_type == ManagedRelType::DirectControl;
                let kind = if is_update {
                    ActionKind::Update
                } else {
                    ActionKind::Create
                };
                if let Some(act) = primary_action(dest_def, kind) {
                    run_validations(dest_def, act, None, child_fields, &FieldMap::new())?;
                }
            }
        }
        Ok(())
    }

    /// Creates or finds each managed `belongs_to` record and copies its key onto this
    /// one, which must reference it before it is written.
    async fn attach_belongs_to<D: DataLayer>(&mut self, ctx: &Context<D>) -> Result<()> {
        for managed in &mut self.managed_relationships {
            let Some(rel) = self.resource.relationship(managed.relationship) else {
                continue;
            };
            if rel.kind != crate::resource::RelKind::BelongsTo {
                continue;
            }
            let dest_def = (rel.destination)();
            let dest_pk = pk_name(dest_def)?;
            let Some(child_fields) = managed.inputs.pop() else {
                continue;
            };
            let related = if child_fields.contains_key(dest_pk) {
                let id = required_pk(&child_fields, dest_pk).map_err(|_| Error::NotFound)?;
                ctx.access().resolve_related(dest_def, id).await?
            } else {
                let action = primary_action(dest_def, ActionKind::Create).ok_or_else(|| {
                    Error::Invalid(format!(
                        "managed relationship needs a create action on {}",
                        dest_def.name
                    ))
                })?;
                Box::pin(Self::for_create(ctx, dest_def, action, child_fields)?.commit_related(ctx))
                    .await?
            };
            for (source, destination) in rel.key_pairs() {
                let value = related.get(destination).cloned().unwrap_or(Value::Null);
                self.fields.insert(source.to_string(), value);
            }
        }
        Ok(())
    }

    /// The prepared attributes, for a caller that writes them itself.
    pub(crate) fn take_fields(&mut self) -> FieldMap {
        std::mem::take(&mut self.fields)
    }

    /// What an update writes: the prepared attributes that differ from the record it
    /// started from. As in Ash, an update writes only the attributes it changes, merged
    /// into the stored row, so one made from a stale copy of the record doesn't write that
    /// copy's other fields back over newer values. Setting a field to the value the copy
    /// holds isn't a change either (`Ash.Changeset` drops it).
    pub(crate) fn changes(&self, fields: FieldMap) -> FieldMap {
        match &self.existing {
            Some(existing) => fields
                .into_iter()
                .filter(|(name, value)| existing.get(name) != Some(value))
                .collect(),
            None => fields,
        }
    }

    /// Writes the prepared record through the data layer.
    pub(crate) async fn persist<D: DataLayer>(
        &mut self,
        ctx: &Context<D>,
        id: Value,
        cascade: &Cascade,
    ) -> Result<FieldMap> {
        let fields = std::mem::take(&mut self.fields);
        match self.action.kind {
            ActionKind::Create => match &self.upsert {
                Some((identity_name, update_fields)) => {
                    let identity = upsert_identity(self.resource, identity_name)?;
                    let plan = crate::UpsertPlan::build(
                        ctx,
                        self.resource,
                        self.action,
                        identity,
                        fields,
                        update_fields,
                    )?;
                    ctx.raw_data().upsert(&plan).await
                }
                None => {
                    ctx.raw_data()
                        .create(&crate::CreatePlan::new(ctx, self.resource, id, fields))
                        .await
                }
            },
            ActionKind::Update => {
                let changes = self.changes(fields);
                let lock = self
                    .existing
                    .as_ref()
                    .and_then(|existing| crate::engine::lock_of(self.action, existing));
                crate::engine::update_guarded(ctx, self.resource, id, changes, lock).await
            }
            ActionKind::Destroy => {
                let existing = self.existing.clone().unwrap_or_else(|| fields.clone());
                crate::engine::persist_destroy(
                    ctx,
                    self.resource,
                    self.action,
                    id,
                    &existing,
                    fields,
                    cascade,
                )
                .await
            }
            kind => Err(Error::WrongActionKind {
                action: self.action.name,
                expected: "create, update, or destroy",
                actual: kind.as_str(),
            }),
        }
    }

    /// Everything after persistence: managed relationships (undoing a create they
    /// fail), redaction, after-action hooks, and the notification when `notify`.
    pub(crate) async fn finish<D: DataLayer>(
        &mut self,
        ctx: &Context<D>,
        id: Value,
        stored: FieldMap,
        notify: bool,
    ) -> Result<View> {
        // A key the data layer assigned, as the record it stored holds it.
        let id = if id.is_null() {
            required_pk(&stored, pk_name(self.resource)?)?
        } else {
            id
        };
        let managed = std::mem::take(&mut self.managed_relationships);
        crate::engine::handle_managed_relationships(
            ctx,
            self.resource,
            id.clone(),
            &stored,
            managed,
        )
        .await?;

        let mut raw = RawRecord::from(stored);
        for hook in std::mem::take(&mut self.after_actions) {
            hook(&mut raw)?;
        }
        let stored = raw.into_fields();

        if notify {
            let mut metadata = ctx.metadata().clone();
            metadata.extend(self.metadata.clone());
            let event = crate::CommittedEvent::new(
                ctx,
                self.resource,
                self.action.name,
                self.action.kind,
                id,
                stored.clone(),
                self.existing.clone(),
                metadata,
            );
            crate::notifier::dispatch_notification(ctx, self.resource, event).await?;
        }
        ctx.present(self.resource, RawRecord::from(stored), None)
    }
}

/// The action of `kind` a write reaches for on its own: the primary one, or the first.
pub(crate) fn primary_action(
    resource: &'static ResourceDef,
    kind: ActionKind,
) -> Option<&'static ActionDef> {
    let of_kind = || resource.actions.iter().filter(move |a| a.kind == kind);
    of_kind().find(|a| a.primary).or_else(|| of_kind().next())
}

pub(crate) fn upsert_identity(
    resource: &'static ResourceDef,
    name: &str,
) -> Result<&'static crate::resource::IdentityDef> {
    resource.identity(name).ok_or_else(|| {
        Error::Invalid(format!(
            "unknown identity `{name}` for upsert on {}",
            resource.name
        ))
    })
}
