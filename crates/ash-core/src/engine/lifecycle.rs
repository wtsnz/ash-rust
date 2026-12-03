use std::future::Future;

use crate::action::{ActionDef, ActionKind, PersistKind};
use crate::changeset::{self, Changeset, DynamicChangeset};
use crate::context::Context;
use crate::data_layer::{CompiledQuery, DataLayer};
use crate::error::{Error, Result};
use crate::filter::Filter;
use crate::pipeline::{expect_kind, expect_persist, pk_name};
use crate::resource::{Resource, ResourceDef};
use crate::value::{FieldMap, Value};
use crate::{RawRecord, View};

use super::query::query;

pub async fn get<R: Resource, D: DataLayer>(ctx: &Context<D>, id: impl Into<Value>) -> Result<R> {
    let pk = pk_name(&R::DEF)?;
    let id: Value = id.into();
    query::<R, D>(ctx)
        .filter(crate::ClientExpr::new(Filter::eq(pk, id)).into_filter())
        .one()
        .await
}

pub async fn create<R: Resource, D: DataLayer>(
    ctx: &Context<D>,
    action: &str,
    input: FieldMap,
) -> Result<R> {
    Changeset::<R>::for_create(ctx, action, input)?
        .commit(ctx)
        .await
}

/// Pre-flight atomicity check for generated update builders before reading by id or
/// running `for_update_on` change/validation callbacks.
#[doc(hidden)]
pub fn __preflight_update<R: Resource, D: DataLayer>(
    ctx: &Context<D>,
    action: &str,
    input: &FieldMap,
    defer_optimistic_lock: bool,
    has_before_actions: bool,
    has_managed_relationships: bool,
) -> Result<()> {
    let action_def = crate::pipeline::action_named(&R::DEF, action)?;
    expect_kind(action_def, ActionKind::Update)?;
    if super::atomic::requires_atomic(action_def) {
        let (accepted, arguments) =
            crate::pipeline::split_input(&R::DEF, action_def, input.clone())?;
        super::atomic::decide_atomic(
            ctx,
            &R::DEF,
            action_def,
            super::atomic::AtomicScope::Preflight {
                defer_optimistic_lock,
                has_before_actions,
                has_managed_relationships,
                assume_accepted_known: false,
            },
            super::atomic::PlanInput::for_ctx(ctx, &R::DEF, accepted, &arguments),
        )?;
    }
    Ok(())
}

pub async fn update<R: Resource, D: DataLayer>(
    ctx: &Context<D>,
    action: &str,
    id: impl Into<Value>,
    input: FieldMap,
) -> Result<R> {
    __preflight_update::<R, D>(ctx, action, &input, true, false, false)?;
    let id: Value = id.into();
    let existing = get::<R, D>(ctx, id).await?;
    Changeset::for_update_on(ctx, action, existing, input)?
        .commit(ctx)
        .await
}

pub async fn update_existing<R: Resource, D: DataLayer>(
    ctx: &Context<D>,
    action: &str,
    existing: R,
    input: FieldMap,
) -> Result<R> {
    Changeset::for_update_on(ctx, action, existing, input)?
        .commit(ctx)
        .await
}

pub async fn destroy<R: Resource, D: DataLayer>(
    ctx: &Context<D>,
    action: &str,
    id: impl Into<Value>,
) -> Result<()> {
    let action_def = crate::pipeline::action_named(&R::DEF, action)?;
    expect_kind(action_def, ActionKind::Destroy)?;
    if super::atomic::requires_atomic(action_def) {
        let empty = FieldMap::new();
        super::atomic::decide_atomic(
            ctx,
            &R::DEF,
            action_def,
            super::atomic::AtomicScope::preflight(true),
            super::atomic::PlanInput::for_ctx(ctx, &R::DEF, FieldMap::new(), &empty),
        )?;
    }
    let id: Value = id.into();
    let existing = get::<R, D>(ctx, id).await?;
    destroy_existing(ctx, action, existing).await
}

pub async fn destroy_existing<R: Resource, D: DataLayer>(
    ctx: &Context<D>,
    action: &str,
    existing: R,
) -> Result<()> {
    destroy_existing_returning(ctx, action, existing).await?;
    Ok(())
}

/// [`destroy_existing`] returning the stored record, which a soft destroy has archived.
pub(crate) async fn destroy_existing_returning<R: Resource, D: DataLayer>(
    ctx: &Context<D>,
    action: &str,
    existing: R,
) -> Result<R> {
    Changeset::for_destroy(ctx, action, existing)?
        .commit(ctx)
        .await
}

pub async fn destroy_dynamic<D: DataLayer>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    action: &'static ActionDef,
    id: impl Into<Value>,
    existing_fields: &FieldMap,
) -> Result<()> {
    let id: Value = id.into();
    let cascade = super::managed::Cascade::new(true);
    destroy_dynamic_with(ctx, resource, action, id, existing_fields, &cascade)
        .await
        .map(|_| ())
}

/// [`destroy_dynamic`] within `cascade`, which decides whether it notifies. Returns the
/// stored fields, which differ from `existing_fields` after a soft destroy.
pub(crate) async fn destroy_dynamic_with<D: DataLayer>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    action: &'static ActionDef,
    id: Value,
    existing_fields: &FieldMap,
    cascade: &super::managed::Cascade,
) -> Result<View> {
    destroy_dynamic_input(
        ctx,
        resource,
        action,
        id,
        existing_fields,
        FieldMap::new(),
        cascade,
    )
    .await
}

/// [`destroy_dynamic_with`] given `input`: the action's arguments, and attributes a soft
/// destroy writes.
async fn destroy_dynamic_input<D: DataLayer>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    action: &'static ActionDef,
    id: Value,
    existing_fields: &FieldMap,
    input: FieldMap,
    cascade: &super::managed::Cascade,
) -> Result<View> {
    let mut existing = existing_fields.clone();
    existing
        .entry(pk_name(resource)?.to_string())
        .or_insert(id.clone());
    DynamicChangeset::for_destroy_with(ctx, resource, action, existing, input)?
        .commit_within(ctx, cascade)
        .await
}

/// A destroy through `action` of the record `id` as the context reads it. As AshGraphql's
/// destroy runs a bulk destroy over the record's query, it runs as one statement when the
/// data layer can and the action allows, with no read first: a hard destroy as a delete,
/// its validations and policies checked in it; a soft destroy as an update (failing when
/// it must be atomic and can't be). Otherwise, and always for an action with an
/// optimistic lock, which checks the version it read, it reads the record and destroys
/// that: one that changed in between isn't found, as Ash's bulk destroy drops it. Either
/// way the read action's policies decide which records it finds, as
/// [`update_dynamic_via`]'s do. Returns the record as it was deleted, or as a soft
/// destroy stored it.
pub async fn destroy_dynamic_by_id<D: DataLayer>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    action: &'static ActionDef,
    id: impl Into<Value>,
) -> Result<View> {
    let id: Value = id.into();
    destroy_dynamic_via(ctx, resource, None, action, id, FieldMap::new()).await
}

/// [`destroy_dynamic_by_id`] through the read `read` (by default the one `action`
/// upgrades with, else the primary read), which decides which records it finds, as an
/// RPC action's `read_action` does; given `input`, the action's arguments and attributes
/// a soft destroy writes.
pub async fn destroy_dynamic_via<D: DataLayer>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    read: Option<&'static ActionDef>,
    action: &'static ActionDef,
    id: impl Into<Value>,
    input: FieldMap,
) -> Result<View> {
    let id: Value = id.into();
    expect_kind(action, ActionKind::Destroy)?;
    let read = match read {
        Some(read) => Some(read),
        None => super::atomic::finding_read(resource, action)?,
    };
    let scope = super::atomic::read_scope(
        resource,
        read,
        ctx.authorization_actor(),
        ctx.tenant(),
        ctx.metadata(),
    )?;
    let planned = crate::pipeline::split_input(resource, action, input.clone()).and_then(
        |(accepted, arguments)| {
            let decision = super::atomic::decide_atomic(
                ctx,
                resource,
                action,
                super::atomic::AtomicScope::ById,
                super::atomic::PlanInput::for_ctx(ctx, resource, accepted, &arguments)
                    .collect_hooks(),
            )?;
            Ok((decision, arguments))
        },
    );
    if let (super::atomic::AtomicDecision::RunAtomic(plan), arguments) =
        found_first(ctx, resource, id.clone(), &scope, planned).await?
    {
        let plan = *plan;
        if super::managed::cascades(resource, action) {
            return ctx
                .atomically(move |tx| async move {
                    DynamicChangeset::commit_atomic_by_id(
                        &tx, resource, action, id, arguments, plan, scope,
                    )
                    .await
                })
                .await;
        }
        return DynamicChangeset::commit_atomic_by_id(
            ctx, resource, action, id, arguments, plan, scope,
        )
        .await;
    }
    let existing = read_visible(ctx, resource, id.clone(), scope).await?;
    let cascade = super::managed::Cascade::new(true);
    destroy_dynamic_input(ctx, resource, action, id, &existing, input, &cascade)
        .await
        .map_err(changed_is_gone)
}

/// A write by id that found its record changed by the time it wrote, as an optimistic
/// lock finds it: the record it meant isn't there, as Ash's bulk update and destroy drop
/// a stale record and AshGraphql and AshTypescript answer it as not found.
fn changed_is_gone(error: Error) -> Error {
    match error {
        Error::StaleRecord { .. } => Error::NotFound,
        other => other,
    }
}

/// A plan for an update or destroy by id, unless its policies forbid it whatever the
/// record: then the record must be found first, as Ash finds it before the change's
/// policies refuse it (they're part of its statement), so that one the actor can't read
/// is [`Error::NotFound`] even where the change is forbidden too. Invalid input fails
/// first, as it does in Ash.
async fn found_first<D: DataLayer, T>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    id: Value,
    scope: &Option<Filter>,
    planned: Result<T>,
) -> Result<T> {
    if matches!(planned, Err(Error::Forbidden)) {
        read_visible(ctx, resource, id, scope.clone()).await?;
    }
    planned
}

/// Record `id` as a read in `ctx` would see it: not another tenant's, nor one outside
/// `scope`, the read that finds it; or, given none, one its primary read hides.
async fn read_visible<D: DataLayer>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    id: Value,
    scope: Option<Filter>,
) -> Result<FieldMap> {
    let pk = pk_name(resource)?;
    let by_id = Some(crate::ClientExpr::new(Filter::eq(pk, id.clone())).into_filter());
    let (filter, tenant) = match scope {
        Some(scope) => {
            let (raw_filter, tenant) = crate::pipeline::apply_tenant_scope(
                resource,
                by_id,
                ctx.tenant().map(str::to_owned),
            )?;
            let env = crate::TemplateEnv::empty()
                .with_actor(ctx.authorization_actor())
                .with_tenant(tenant.as_deref())
                .with_context(ctx.metadata());
            let planned = crate::read_plan::plan_filter_with_filled(
                resource,
                &env,
                crate::TrustedExpr::Filter(raw_filter.unwrap_or_else(Filter::true_)),
                vec![scope],
            )?;
            (Some(planned), tenant)
        }
        None => {
            let (filter, tenant) =
                crate::pipeline::visible_scope(resource, by_id, ctx.tenant().map(str::to_owned))?;
            let env = crate::TemplateEnv::empty()
                .with_actor(ctx.authorization_actor())
                .with_tenant(tenant.as_deref())
                .with_context(ctx.metadata());
            let filter = filter
                .map(|filter| {
                    crate::read_plan::plan_filter_with_filled(
                        resource,
                        &env,
                        crate::TrustedExpr::Filter(filter),
                        Vec::new(),
                    )
                })
                .transpose()?;
            (filter, tenant)
        }
    };
    ctx.raw_data()
        .run_query(&crate::QueryPlan::new(
            ctx,
            resource,
            &CompiledQuery {
                filter,
                tenant,
                actor: ctx.authorization_actor().cloned(),
                context: ctx.metadata().clone(),
                ..CompiledQuery::default()
            },
        ))
        .await?
        .into_iter()
        .next()
        .ok_or(Error::NotFound)
}

/// Runs a create through `action` on any resource, as a typed create would.
pub async fn create_dynamic<D: DataLayer>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    action: &'static ActionDef,
    input: FieldMap,
) -> Result<View> {
    DynamicChangeset::for_create(ctx, resource, action, input)?
        .commit(ctx)
        .await
}

/// Runs an update through `action` of the record `id` as the context reads it, as a
/// typed update would. As in Ash, it runs as one statement when the data layer can and
/// the action allows: the update by id, with its validations and policies checked in it,
/// and no read first. Otherwise, and always for an action with an optimistic lock, which
/// checks the version it read, it reads the record and updates that: one that changed in
/// between isn't found, as Ash's bulk update drops it. Either way it finds the record as
/// AshGraphql and AshTypescript do, through the read action, whose policies the actor
/// must pass: one it can't read is [`Error::NotFound`].
pub async fn update_dynamic<D: DataLayer>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    action: &'static ActionDef,
    id: impl Into<Value>,
    input: FieldMap,
) -> Result<View> {
    let id: Value = id.into();
    update_dynamic_via(ctx, resource, None, action, id, input).await
}

/// [`update_dynamic`] through the read `read` (by default the one `action`
/// upgrades with, else the primary read), which decides which records it finds, as an
/// RPC action's `read_action` does.
pub async fn update_dynamic_via<D: DataLayer>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    read: Option<&'static ActionDef>,
    action: &'static ActionDef,
    id: impl Into<Value>,
    input: FieldMap,
) -> Result<View> {
    let id: Value = id.into();
    expect_kind(action, ActionKind::Update)?;
    let read = match read {
        Some(read) => Some(read),
        None => super::atomic::finding_read(resource, action)?,
    };
    let scope = super::atomic::read_scope(
        resource,
        read,
        ctx.authorization_actor(),
        ctx.tenant(),
        ctx.metadata(),
    )?;
    let planned = crate::pipeline::split_input(resource, action, input.clone()).and_then(
        |(accepted, arguments)| {
            let decision = super::atomic::decide_atomic(
                ctx,
                resource,
                action,
                super::atomic::AtomicScope::ById,
                super::atomic::PlanInput::for_ctx(ctx, resource, accepted, &arguments)
                    .collect_hooks(),
            )?;
            Ok((decision, arguments))
        },
    );
    if let (super::atomic::AtomicDecision::RunAtomic(plan), arguments) =
        found_first(ctx, resource, id.clone(), &scope, planned).await?
    {
        return DynamicChangeset::commit_atomic_by_id(
            ctx, resource, action, id, arguments, *plan, scope,
        )
        .await;
    }
    let existing = read_visible(ctx, resource, id.clone(), scope).await?;
    update_existing_dynamic(ctx, resource, action, existing, input)
        .await
        .map_err(changed_is_gone)
}

/// [`update_dynamic`] of a record already read, as `ctx` sees it: no second read.
pub async fn update_existing_dynamic<D: DataLayer>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    action: &'static ActionDef,
    existing: FieldMap,
    input: FieldMap,
) -> Result<View> {
    expect_kind(action, ActionKind::Update)?;
    DynamicChangeset::for_update(ctx, resource, action, existing, input)?
        .commit(ctx)
        .await
}

/// Create that runs the changeset pipeline, then a persist callback instead of the data layer.
pub async fn manual_create<R, D, F, Fut>(
    ctx: &Context<D>,
    action: &str,
    input: FieldMap,
    persist: F,
) -> Result<R>
where
    R: Resource,
    D: DataLayer,
    F: FnOnce(&Context<D>, RawRecord) -> Fut,
    Fut: Future<Output = Result<RawRecord>>,
{
    let changeset = Changeset::<R>::for_create(ctx, action, input)?;
    expect_persist(changeset.action(), PersistKind::Manual)?;
    changeset::authorize(&changeset, ctx)?;
    let record = RawRecord::from(changeset.attributes().clone());
    let mut changeset = changeset.into_dynamic();
    let stored = persist(ctx, record).await?.into_fields();
    let id = crate::value::required_pk(&stored, pk_name(&R::DEF)?)?;
    changeset.finish(ctx, id, stored, true).await?.into_record()
}
