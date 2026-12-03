//! Kernel for a resource/action engine in the Ash style.
//!
//! Resources are static metadata. The engine runs named actions against a
//! [`DataLayer`], and read policies compile to filters so unauthorized rows
//! never come back.

mod access;
mod action;
mod actor;
mod aggregate;
mod atomic;
mod bulk;
mod changeset;
mod context;
pub mod credential_version;
pub use credential_version::CredentialVersionRule;
mod cursor;
mod data_layer;
#[doc(hidden)]
pub mod default_value;
#[doc(hidden)]
pub mod derived;
mod engine;
mod error;
mod event;
mod execution_plan;
mod expr;
mod extension;
mod filter;
mod guarded;
pub mod input;
mod keys;
mod multi;
mod notifier;
mod pipeline;
mod policy;
mod presentation;
mod read_plan;
mod registry;
mod rel;
mod resource;
#[doc(hidden)]
pub mod returned;
mod snapshot;
pub mod store;
mod trusted_nodes;
mod types;
mod value;
mod write_plan;

pub use execution_plan::{
    AtomicDestroyPlan, AtomicUpdatePlan, BulkCreatePlan, BulkDestroyPlan, BulkUpdatePlan,
    CountPlan, CreatePlan, DestroyPlan, PerKeyPlan, PlanScope, QueryPlan, QueryWithCountPlan,
    UpdatePlan,
};
pub use write_plan::UpsertPlan;

pub use access::{
    CredentialReadPermit, CredentialWritePermit, PreparedRead, ReadRequest, ScopedAccess,
};
pub use action::{
    ActionDef, ActionKind, ActionTarget, AfterActionFn, AfterTransactionFn, ArgumentDef,
    BeforeActionFn, Change, ChangeContext, Countable, CustomChange, CustomValidation,
    DynamicAfterActionHook, DynamicAfterTransactionHook, DynamicBeforeActionHook, ManagedRelType,
    MetadataDef, Pagination, PersistKind, PreparationDef, Validation, ValidationContext,
    apply_argument_defaults,
};
pub use actor::{Actor, ActorId};
pub use aggregate::{AggregateDef, AggregateKind};
pub use ash_macros::{AshEnum, AshTypedMap, AshUnion, Resource, define, domain, expr, resource};
pub use atomic::{Atomic, AtomicCondition, AtomicContext, AtomicUpdate};
pub use bulk::{
    BulkCreateOptions, BulkDestroyOptions, BulkResult, BulkTransaction, BulkUpdateOptions,
    bulk_create, bulk_destroy, bulk_update,
};
pub use changeset::{
    AfterActionHook, AfterTransactionHook, BeforeActionHook, Changeset, DynamicChangeset,
    DynamicChangesetHook, IntoFieldMap, ManagedRelationshipSpec,
};
pub use context::{Context, Runtime};
pub use data_layer::{
    CompiledQuery, DataLayer, NoDataLayer, PerKey, SchemaSupport, Sort, TransactionSupport,
};
pub use engine::{
    __preflight_update, KeysetCursor, Load, Page, Query, RelatedQuery, ViewLoad, after_read,
    build_keyset_filter, count_related_query, create, create_dynamic, destroy, destroy_dynamic,
    destroy_dynamic_by_id, destroy_dynamic_via, destroy_existing, get,
    handle_managed_relationships, keyset_sort, keyset_values, load_on, load_one_on, load_related,
    load_related_query, load_views, manual_create, query, record_visible, run, scope_read, update,
    update_dynamic, update_dynamic_via, update_existing, update_existing_dynamic,
};
pub use error::{Error, Result};
pub use event::{CommittedEvent, EventReader, NotifierGrant, ScopedNotifier, SubscriptionScope};
pub use expr::{
    BinaryOp, BuiltinFn, CalculationDef, CalculationSource, EvalContext, EvalHost, Expr, ExprRef,
    ExprSource, FillReport, KeysetExpr, PlanNode, ProjectedExpr, RecordHost, SnapshotHost,
    StaticExpr, Template, TemplateEnv, Traversal, TrustLevel, UnaryOp, apply_named,
    apply_named_with_args, apply_named_with_env, bind_and_type, bind_expr, bind_filled_and_type,
    bind_filled_expr, check_literal_null_eq, compare_expr_values, eval_expr, fill_template,
    promote_numeric_types, strong_lit_type, synth_type, typecheck_expr, unify_branch_types,
    unify_expr_types,
};
pub use extension::ResourceExtension;
pub use filter::{Filter, like_matches, text_matches};
pub use guarded::Guarded;
pub use keys::{
    Aggregate, AggregateName, Attr, Calc, CalcName, FieldName, RelName, Relation, TextValue,
};
pub use multi::{BoundMulti, IntoChangeset, Multi, MultiResult};
pub use notifier::{Notification, Notifier, SyncFnNotifier};
pub use pipeline::visible_scope;
pub use policy::{
    Check, FieldPolicyDef, PolicyDef, PolicyEffect, PolicyWhen, authorize_write, check_to_filter,
    compile_read_filter, field_policy_fields, guard_input_filter, guard_input_sort, hidden_fields,
    redact_fields,
};
pub use policy::{field_read_condition, field_read_condition_with_env};
pub use presentation::{PresentedValue, Presenter, RawRecord, RelationshipSource, View};
pub use read_plan::{
    ClientExpr, TrustedExpr, plan_client_sort, plan_client_sort_with_env, plan_filled_filter,
    plan_filter, plan_filter_with_env, related_read_filter, related_read_filter_with_context,
};
pub use registry::{BoxFuture, DataLayerRegistry, DynDataLayer, DynSchemaSupport, StoreRegistry};
pub use rel::Rel;
pub use resource::{
    AttrType, AttributeDef, CheckDef, DataLayerKind, Domain, DomainDef, EmbeddedType, IdentityDef,
    IndexDef, LoadedRow, MapField, MultitenancyDef, MultitenancyStrategy, OnDelete, OnUpdate,
    RelKind, RelationshipDef, Resource, ResourceDef, ResourceExt, StatementDef, UnionMember,
    utc_now_iso8601, utc_now_timestamp,
};
pub use snapshot::FilterMatch;
pub use store::{
    DefaultStore, HasStore, MemoryStore, PostgresStore, SqliteStore, StoreTag,
    default_store_type_id,
};
pub use trusted_nodes::{BoundFragment, DistinctOn, FragmentPart, ReadLock, SqlFragment};
pub use types::{
    AshEnum, AshType, Binary, CiString, Date, Decimal, Float, Inet, TimePrecision, UtcDateTime,
    UtcDateTimeUsec, Vector, canonical_text, check_vector, compare_decimal, compare_typed,
    format_inet, format_vector, parse_vector,
};
pub use value::{
    ConstValue, FieldMap, IntoOption, Value, get_metadata, optional_int, optional_uuid, pk_cast,
    put_metadata, required_pk, required_string, required_uuid, union_value,
};

/// Typestate marker: a required action input has not been set yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputUnset;

/// Typestate marker: a required action input has been set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputSet;

#[macro_export]
macro_rules! static_expr {
    ($expr:expr) => {
        $crate::ExprSource::cached(|| {
            static CACHE: ::std::sync::OnceLock<$crate::StaticExpr> = ::std::sync::OnceLock::new();
            CACHE.get_or_init(|| $crate::StaticExpr::new($expr))
        })
    };
}

#[macro_export]
macro_rules! fields {
    ($($key:expr => $value:expr),* $(,)?) => {{
        #[allow(unused_mut)]
        let mut map = $crate::FieldMap::new();
        $(
            map.insert(::std::string::String::from($key), $crate::Value::from($value));
        )*
        map
    }};
}
