//! End-to-end verification of typed, nested, and shaped relationship loads (`Load<R>`,
//! `Query::load_rel_with`, `Query::with_load`, `load_on`, `load_one_on`, `ResourceExt::load_with`)
//! across Memory, SQLite, and Postgres:
//!
//! 1. Chirper's exact case (`Chirp -> author -> chirps_count`, plus `likes_count` and `edited`)
//!    in one typed query, with query-count verification proving batching (no N+1).
//! 2. Three-level nested load (`Org -> projects (filtered/sorted/limited/offset) -> tasks
//!    (with calc, calc_with_args, aggregate, and M2M tags)`), explicit destination read action
//!    with arguments and `after_action` preparation, and query-count verification.
//! 3. Authorization at every depth: read-policy filtering, field-policy redaction (`Guarded<T>`,
//!    `Option<T>`, calculations, policy-operand stripping, hidden FK traversal, hidden
//!    relationship field), `Error::Forbidden` propagation, multitenancy isolation, and
//!    client-originated `public` visibility rejection on sensitive fields.
//! 4. `load_on` / `load_one_on` / `load_with` on already-fetched records (0 root queries for
//!    relationship-only loads, preserving already-loaded relationships when loading root
//!    aggregates/calcs, hidden FK recovery, empty-vec handling, and validation errors).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ash_core::{
    Actor, ClientExpr, DataLayer, Error, FieldMap, Filter, Guarded, Load, PerKey, RelatedQuery,
    Resource, ResourceDef, ResourceExt, ResourceExtension, Result, Runtime, TransactionSupport,
    Value, ViewLoad, fields, load_on, load_related, load_views, resource,
};
use ash_memory::Memory;
use ash_postgres::Postgres;
use ash_sqlite::Sqlite;
use uuid::Uuid;

// ============================================================================
// Counting DataLayer wrapper (works over Memory, SQLite, and Postgres)
// ============================================================================

#[derive(Clone)]
struct Counting<D> {
    inner: D,
    reads: Arc<Mutex<Vec<&'static str>>>,
}

impl<D> Counting<D> {
    fn new(inner: D) -> Self {
        Self {
            inner,
            reads: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn clear(&self) {
        self.reads.lock().unwrap().clear();
    }

    fn take_reads(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.reads.lock().unwrap())
    }
}

impl<D: DataLayer + Clone> DataLayer for Counting<D> {
    async fn create(&self, plan: &ash_core::CreatePlan<'_>) -> Result<FieldMap> {
        self.inner.create(plan).await
    }

    async fn update(&self, plan: &ash_core::UpdatePlan<'_>) -> Result<FieldMap> {
        self.inner.update(plan).await
    }

    async fn destroy(&self, plan: &ash_core::DestroyPlan<'_>) -> Result<()> {
        self.inner.destroy(plan).await
    }

    async fn run_query(&self, plan: &ash_core::QueryPlan<'_>) -> Result<Vec<FieldMap>> {
        self.reads.lock().unwrap().push(plan.resource().name);
        self.inner.run_query(plan).await
    }

    fn can_run_query_per_key(&self, resource: &ResourceDef, by: &PerKey<'_>) -> bool {
        self.inner.can_run_query_per_key(resource, by)
    }

    async fn run_query_per_key(
        &self,
        plan: &ash_core::PerKeyPlan<'_>,
    ) -> Result<Vec<Vec<FieldMap>>> {
        self.reads.lock().unwrap().push(plan.resource().name);
        self.inner.run_query_per_key(plan).await
    }

    async fn count(&self, plan: &ash_core::CountPlan<'_>) -> Result<usize> {
        self.reads.lock().unwrap().push(plan.resource().name);
        self.inner.count(plan).await
    }
}

// ============================================================================
// Domain 1: Chirper (User -> Chirp -> Like)
// ============================================================================

pub mod user {
    use super::chirp::Chirp;
    use super::*;

    resource! {
        User {
            table "tnl_users";

            attributes {
                id: Uuid [pk];
                handle: String;
            }

            relationships {
                has_many chirps: Chirp [fk: author_id];
            }

            aggregates {
                chirps_count: Option<i64> = count(chirps);
            }

            actions {
                create create { primary; accept [handle]; }
                read read { primary; }
            }
        }
    }
}

pub mod chirp {
    use super::like::Like;
    use super::user::User;
    use super::*;

    resource! {
        Chirp {
            table "tnl_chirps";

            attributes {
                id: Uuid [pk];
                author_id: Uuid;
                body: String;
                created_seq: i64;
                updated_seq: i64;
            }

            relationships {
                belongs_to author: User [fk: author_id];
                has_many likes: Like [fk: chirp_id];
            }

            calculations {
                edited: bool = updated_seq != created_seq;
            }

            aggregates {
                likes_count: Option<i64> = count(likes);
            }

            actions {
                create create { primary; accept [author_id, body, created_seq, updated_seq]; }
                read read { primary; }
                destroy destroy { primary; }
            }
        }
    }
}

pub mod like {
    use super::chirp::Chirp;
    use super::*;

    resource! {
        Like {
            table "tnl_likes";

            attributes {
                id: Uuid [pk];
                chirp_id: Uuid;
            }

            relationships {
                belongs_to chirp: Chirp [fk: chirp_id];
            }

            actions {
                create create { primary; accept [chirp_id]; }
                read read { primary; }
                destroy destroy { primary; }
            }
        }
    }
}

use chirp::Chirp;
use like::Like;
use user::User;

// ============================================================================
// Domain 2: Three-level hierarchy (Org -> Project -> Task -> Comment / Tag)
// ============================================================================

static PROJECT_AFTER_READ_ORGS: std::sync::LazyLock<Mutex<Vec<Uuid>>> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));
static PROJECT_AFTER_READ_CALLS: AtomicUsize = AtomicUsize::new(0);

fn record_project_after_read(
    arguments: &FieldMap,
    records: &mut [ash_core::RawRecord],
) -> Result<()> {
    PROJECT_AFTER_READ_CALLS.fetch_add(1, Ordering::SeqCst);
    if arguments.get("fail") == Some(&Value::Bool(true)) {
        return Err(Error::Invalid("after_action refused".into()));
    }
    {
        let mut orgs = PROJECT_AFTER_READ_ORGS.lock().unwrap();
        for rec in records.iter() {
            if let Some(Value::Uuid(org_id)) = rec.get("org_id") {
                orgs.push(*org_id);
            }
        }
    }
    for rec in records.iter_mut() {
        if let Some(Value::String(title)) = rec.get("title").cloned() {
            rec.insert("title".into(), Value::String(format!("[ok] {title}")));
        }
    }
    Ok(())
}

pub mod org {
    use super::project::Project;
    use super::*;

    resource! {
        Org {
            table "tnl_orgs";

            attributes {
                id: Uuid [pk];
                name: String;
            }

            relationships {
                has_many projects: Project [fk: org_id];
                has_one latest_project: Project [fk: org_id];
            }

            actions {
                create create { primary; accept [name]; }
                read read { primary; }
            }
        }
    }
}

pub mod project {
    use super::org::Org;
    use super::task::Task;
    use super::*;

    resource! {
        Project {
            table "tnl_projects";

            attributes {
                id: Uuid [pk];
                org_id: Uuid;
                title: String;
                priority: i64;
                archived: bool = false;
            }

            relationships {
                belongs_to org: Org [fk: org_id];
                has_many tasks: Task [fk: project_id];
            }

            actions {
                create create { primary; accept [org_id, title, priority, archived]; }
                read read {
                    primary;
                    prepare filter(archived == false);
                }
                read with_archived {}
                read by_title {
                    argument title: String;
                    prepare filter(title == arg(title));
                }
                read by_floor {
                    argument floor: i64 [default: 0];
                    argument fail: bool [default: false];
                    prepare filter(archived == false);
                    prepare filter(priority >= arg(floor));
                    prepare after_action(record_project_after_read);
                }
            }
        }
    }
}

pub mod task {
    use super::comment::Comment;
    use super::project::Project;
    use super::tag::Tag;
    use super::task_tag::TaskTag;
    use super::*;

    resource! {
        Task {
            table "tnl_tasks";

            attributes {
                id: Uuid [pk];
                project_id: Uuid;
                title: String;
                points: i64;
            }

            relationships {
                belongs_to project: Project [fk: project_id];
                has_many comments: Comment [fk: task_id];
                many_to_many tags: Tag [through: TaskTag, source_fk: task_id, dest_fk: tag_id];
            }

            calculations {
                doubled: i64 = points * 2;
                weighted(mult: i64): i64 = points * arg(mult);
            }

            aggregates {
                comment_count: Option<i64> = count(comments);
            }

            actions {
                create create { primary; accept [project_id, title, points]; }
                read read { primary; }
            }
        }
    }
}

pub mod comment {
    use super::task::Task;
    use super::*;

    resource! {
        Comment {
            table "tnl_comments";

            attributes {
                id: Uuid [pk];
                task_id: Uuid;
                body: String;
            }

            relationships {
                belongs_to task: Task [fk: task_id];
            }

            actions {
                create create { primary; accept [task_id, body]; }
                read read { primary; }
            }
        }
    }
}

pub mod tag {
    use super::*;

    resource! {
        Tag {
            table "tnl_tags";

            attributes {
                id: Uuid [pk];
                name: String;
            }

            actions {
                create create { primary; accept [name]; }
                read read { primary; }
            }
        }
    }
}

pub mod task_tag {
    use super::*;

    resource! {
        TaskTag {
            table "tnl_task_tags";

            attributes {
                id: Uuid [pk];
                task_id: Uuid;
                tag_id: Uuid;
            }

            actions {
                create create { primary; accept [task_id, tag_id]; }
                read read { primary; }
            }
        }
    }
}

use comment::Comment;
use org::Org;
use project::Project;
use tag::Tag;
use task::Task;
use task_tag::TaskTag;

// ============================================================================
// Domain 3: Authorization, field policies, hidden FK, sensitive fields, tenancy
// ============================================================================

#[derive(Debug)]
struct VaultSensitive;

impl ResourceExtension for VaultSensitive {
    fn name(&self) -> &'static str {
        "vault_sensitive"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn sensitive_attribute(&self, field: &str) -> bool {
        field == "vault_key"
    }
}

static VAULT_SENSITIVE: VaultSensitive = VaultSensitive;

pub mod sec_member {
    use super::*;

    resource! {
        SecMember {
            table "tnl_sec_members";

            actor { role: String; }

            attributes {
                id: Uuid [pk];
                name: String;
            }

            policies {
                policy always { authorize_if always; }
            }

            actions {
                create create { primary; accept [id, name]; }
                read read { primary; }
            }
        }
    }
}

pub mod forbidden_item {
    use ash_core::{
        ActionDef, ActionKind, AttrType, AttributeDef, Check, PolicyDef, PolicyEffect, PolicyWhen,
    };

    use super::*;

    /// Manual `Resource` with a policy covering only `create` (no policy covers `read`),
    /// exercising runtime `Error::Forbidden` propagation from nested relationship loads.
    #[derive(Clone, Debug, PartialEq)]
    pub struct ForbiddenItem {
        pub id: Uuid,
        pub org_id: Uuid,
        pub secret: String,
    }

    impl Resource for ForbiddenItem {
        type Store = ash_core::DefaultStore;

        const DEF: ResourceDef = ResourceDef {
            name: "ForbiddenItem",
            table: "tnl_forbidden_items",
            attributes: &[
                AttributeDef::uuid_pk("id"),
                AttributeDef::required("org_id", AttrType::Uuid),
                AttributeDef::required("secret", AttrType::String),
            ],
            relationships: &[],
            actions: &[
                ActionDef::create("create")
                    .primary()
                    .accept(&["org_id", "secret"]),
                ActionDef::read("read").primary(),
            ],
            policies: &[PolicyDef::when(
                PolicyWhen::ActionType(ActionKind::Create),
                &[PolicyEffect::AuthorizeIf(Check::Always)],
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
            data_layer: ash_core::DataLayerKind::Memory,
            timestamps: None,
            store_type_id: ash_core::default_store_type_id,
            store_name: "DefaultStore",
            multitenancy: None,
        };

        fn pk(&self) -> Value {
            Value::Uuid(self.id)
        }

        fn to_fields(&self) -> FieldMap {
            let mut map = FieldMap::new();
            map.insert("id".into(), Value::Uuid(self.id));
            map.insert("org_id".into(), Value::Uuid(self.org_id));
            map.insert("secret".into(), Value::String(self.secret.clone()));
            map
        }

        fn from_fields(fields: &FieldMap) -> Result<Self> {
            let id = match fields.get("id") {
                Some(Value::Uuid(id)) => *id,
                _ => return Err(Error::Invalid("missing ForbiddenItem.id".into())),
            };
            let org_id = match fields.get("org_id") {
                Some(Value::Uuid(id)) => *id,
                _ => return Err(Error::Invalid("missing ForbiddenItem.org_id".into())),
            };
            let secret = match fields.get("secret") {
                Some(Value::String(s)) => s.clone(),
                _ => return Err(Error::Invalid("missing ForbiddenItem.secret".into())),
            };
            Ok(Self { id, org_id, secret })
        }
    }
}

pub mod sec_org {
    use super::forbidden_item::ForbiddenItem;
    use super::restricted_note::RestrictedNote;
    use super::sec_project::SecProject;
    use super::tenant_task::TenantTask;
    use super::*;

    resource! {
        SecOrg {
            table "tnl_sec_orgs";

            actor { role: String; }

            attributes {
                id: Uuid [pk];
                owner_id: Uuid;
                name: String;
                public: bool;
                internal_code: String;
            }

            relationships {
                has_many sec_projects: SecProject [fk: org_id];
                has_many hidden_projects: SecProject [fk: org_id];
                has_many restricted_notes: RestrictedNote [fk: org_id];
                has_many forbidden_items: ForbiddenItem [fk: org_id];
                has_many hidden_forbidden_items: ForbiddenItem [fk: org_id];
                has_many tenant_tasks: TenantTask [fk: project_id];
            }

            policies {
                policy action_type(read) {
                    authorize_if actor_attribute_equals(role, "admin");
                    authorize_if relates_to_actor(owner_id);
                    authorize_if expr(public == true);
                }
                policy action_type(create) { authorize_if always; }
            }

            field_policies {
                field internal_code {
                    authorize_if actor_attribute_equals(role, "admin");
                    authorize_if relates_to_actor(owner_id);
                }
                field hidden_projects {
                    authorize_if actor_attribute_equals(role, "admin");
                }
                field hidden_forbidden_items {
                    authorize_if actor_attribute_equals(role, "admin");
                }
            }

            actions {
                create create { primary; accept [owner_id, name, public, internal_code]; }
                read read { primary; }
            }
        }
    }
}

pub mod sec_project {
    use super::sec_member::SecMember;
    use super::sec_org::SecOrg;
    use super::sec_task::SecTask;
    use super::*;

    resource! {
        SecProject {
            table "tnl_sec_projects";

            actor { role: String; }

            attributes {
                id: Uuid [pk];
                org_id: Uuid;
                owner_id: Uuid;
                title: String;
                public: bool;
                secret_code: String;
                api_token: Option<String>;
                risk_level: i64;
                vault_key: Option<String>;
            }

            extensions [&VAULT_SENSITIVE]

            relationships {
                belongs_to sec_org: SecOrg [fk: org_id];
                belongs_to owner: SecMember [fk: owner_id];
                has_many sec_tasks: SecTask [fk: project_id];
            }

            calculations {
                risk_score: i64 = risk_level * 10;
            }

            policies {
                policy action_type(read) {
                    authorize_if actor_attribute_equals(role, "admin");
                    authorize_if relates_to_actor(owner_id);
                    authorize_if expr(public == true);
                }
                policy action(admin_only) {
                    authorize_if actor_attribute_equals(role, "admin");
                }
                policy action_type(create) { authorize_if always; }
            }

            field_policies {
                field secret_code {
                    authorize_if actor_attribute_equals(role, "admin");
                    authorize_if relates_to_actor(owner_id);
                }
                field api_token {
                    authorize_if actor_attribute_equals(role, "admin");
                    authorize_if expr(risk_score < 50);
                }
                // Hide FK column from non-admins; `owner` relationship still traverses it.
                field owner_id {
                    authorize_if actor_attribute_equals(role, "admin");
                }
            }

            actions {
                create create {
                    primary;
                    accept [org_id, owner_id, title, public, secret_code, api_token, risk_level, vault_key];
                }
                read read { primary; }
                read admin_only {}
            }
        }
    }
}

pub mod sec_null_fk {
    use super::forbidden_item::ForbiddenItem;
    use super::sec_member::SecMember;
    use super::sec_project::SecProject;
    use super::tenant_project::TenantProject;
    use super::*;

    resource! {
        SecNullFk {
            table "tnl_sec_null_fks";

            actor { role: String; }

            attributes {
                id: Uuid [pk];
                sponsor_id: Option<Uuid>;
                title: String;
            }

            relationships {
                belongs_to tenant_sponsor: TenantProject [fk: sponsor_id];
                belongs_to forbidden_sponsor: ForbiddenItem [fk: sponsor_id];
                belongs_to optional_sponsor: SecMember [fk: sponsor_id];
                belongs_to parent_project: SecProject [fk: sponsor_id];
            }

            field_policies {
                field sponsor_id {
                    authorize_if actor_attribute_equals(role, "admin");
                }
            }

            actions {
                create create { primary; accept [sponsor_id, title]; }
                read read { primary; }
            }
        }
    }
}

pub mod sec_task {
    use super::sec_project::SecProject;
    use super::*;

    resource! {
        SecTask {
            table "tnl_sec_tasks";

            actor { role: String; }

            attributes {
                id: Uuid [pk];
                project_id: Uuid;
                owner_id: Uuid;
                title: String;
                public: bool;
                secret_note: String;
                points: i64;
            }

            relationships {
                belongs_to sec_project: SecProject [fk: project_id];
            }

            calculations {
                bonus_calc: i64 = points * 5;
            }

            policies {
                policy action_type(read) {
                    authorize_if actor_attribute_equals(role, "admin");
                    authorize_if relates_to_actor(owner_id);
                    authorize_if expr(public == true);
                }
                policy action_type(create) { authorize_if always; }
            }

            field_policies {
                field secret_note {
                    authorize_if actor_attribute_equals(role, "admin");
                    authorize_if relates_to_actor(owner_id);
                }
                field bonus_calc {
                    authorize_if actor_attribute_equals(role, "admin");
                }
            }

            actions {
                create create { primary; accept [project_id, owner_id, title, public, secret_note, points]; }
                read read { primary; }
            }
        }
    }
}

pub mod restricted_note {
    use super::sec_org::SecOrg;
    use super::*;

    resource! {
        RestrictedNote {
            table "tnl_restricted_notes";

            actor { role: String; }

            attributes {
                id: Uuid [pk];
                org_id: Uuid;
                body: String;
            }

            relationships {
                belongs_to sec_org: SecOrg [fk: org_id];
            }

            policies {
                policy action_type(read) {
                    authorize_if actor_attribute_equals(role, "admin");
                }
                policy action_type(create) { authorize_if always; }
            }

            actions {
                create create { primary; accept [org_id, body]; }
                read read { primary; }
            }
        }
    }
}

pub mod tenant_project {
    use super::tenant_task::TenantTask;
    use super::*;

    resource! {
        TenantProject {
            table "tnl_tenant_projects";

            multitenancy {
                strategy: attribute;
                attribute: tenant_key;
            }

            attributes {
                id: Uuid [pk];
                tenant_key: String;
                title: String;
            }

            relationships {
                has_many tasks: TenantTask [fk: project_id];
            }

            actions {
                create create { primary; accept [title]; }
                read read { primary; }
            }
        }
    }
}

pub mod tenant_task {
    use super::tenant_project::TenantProject;
    use super::*;

    resource! {
        TenantTask {
            table "tnl_tenant_tasks";

            multitenancy {
                strategy: attribute;
                attribute: tenant_key;
            }

            attributes {
                id: Uuid [pk];
                tenant_key: String;
                project_id: Uuid;
                title: String;
            }

            relationships {
                belongs_to project: TenantProject [fk: project_id];
            }

            actions {
                create create { primary; accept [project_id, title]; }
                read read { primary; }
            }
        }
    }
}

// ============================================================================
// Domain 4: Audited M2M (B1, N2), LimitedNote (B2), Composite Keys (SF1),
//           Collision-free Truck (SF7), Self-referential TreeNode (N3)
// ============================================================================

static AUDITED_JOIN_SEEN_TASKS: std::sync::LazyLock<Mutex<Vec<Uuid>>> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));
static AUDITED_TAG_SEEN_COUNTS: std::sync::LazyLock<Mutex<Vec<(Uuid, usize)>>> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));
static COMP_ITEM_SEEN_ORDERS: std::sync::LazyLock<Mutex<Vec<(Uuid, i64)>>> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));

fn audited_join_after_read(
    _arguments: &FieldMap,
    records: &mut [ash_core::RawRecord],
) -> Result<()> {
    let mut seen = AUDITED_JOIN_SEEN_TASKS.lock().unwrap();
    for rec in records.iter() {
        if rec.get("mode") == Some(&Value::String("reject".into())) {
            return Err(Error::Invalid("join after_action refused".into()));
        }
        if let Some(Value::Uuid(task_id)) = rec.get("task_id") {
            seen.push(*task_id);
        }
    }
    Ok(())
}

fn audited_tag_after_read(
    _arguments: &FieldMap,
    records: &mut [ash_core::RawRecord],
) -> Result<()> {
    let mut counts: std::collections::HashMap<Uuid, usize> = std::collections::HashMap::new();
    for rec in records.iter() {
        if let Some(Value::Uuid(id)) = rec.get("id") {
            *counts.entry(*id).or_default() += 1;
        }
    }
    let mut log = AUDITED_TAG_SEEN_COUNTS.lock().unwrap();
    for (id, count) in counts {
        log.push((id, count));
    }
    Ok(())
}

fn comp_item_after_read(_arguments: &FieldMap, records: &mut [ash_core::RawRecord]) -> Result<()> {
    let mut seen = COMP_ITEM_SEEN_ORDERS.lock().unwrap();
    for rec in records.iter() {
        if let (Some(Value::Uuid(org_id)), Some(Value::Int(order_no))) =
            (rec.get("org_id"), rec.get("order_no"))
        {
            seen.push((*org_id, *order_no));
        }
    }
    Ok(())
}

pub mod audited_task {
    use super::audited_tag::AuditedTag;
    use super::audited_task_tag::AuditedTaskTag;
    use super::*;

    resource! {
        AuditedTask {
            table "tnl_audited_tasks";

            attributes {
                id: Uuid [pk];
                title: String;
            }

            relationships {
                many_to_many tags: AuditedTag [through: AuditedTaskTag, source_fk: task_id, dest_fk: tag_id];
            }

            actions {
                create create { primary; accept [title]; }
                read read { primary; }
            }
        }
    }
}

pub mod audited_tag {
    use super::*;

    resource! {
        AuditedTag {
            table "tnl_audited_tags";

            attributes {
                id: Uuid [pk];
                name: String;
            }

            actions {
                create create { primary; accept [name]; }
                read read {
                    primary;
                    prepare after_action(audited_tag_after_read);
                }
            }
        }
    }
}

pub mod audited_task_tag {
    use super::*;

    resource! {
        AuditedTaskTag {
            table "tnl_audited_task_tags";

            actor { role: String; }

            attributes {
                id: Uuid [pk];
                task_id: Uuid;
                tag_id: Uuid;
                visible: bool = true;
                mode: String = "ok";
            }

            policies {
                policy action_type(read) {
                    authorize_if actor_attribute_equals(role, "admin");
                    authorize_if expr(visible == true);
                }
                policy action_type(create) { authorize_if always; }
            }

            actions {
                create create { primary; accept [task_id, tag_id, visible, mode]; }
                read read {
                    primary;
                    prepare after_action(audited_join_after_read);
                }
            }
        }
    }
}

pub mod limited_note {
    use super::limited_reaction::LimitedReaction;
    use super::user::User;
    use super::*;

    resource! {
        LimitedNote {
            table "tnl_limited_notes";

            attributes {
                id: Uuid [pk];
                author_id: Uuid;
                body: String;
            }

            relationships {
                belongs_to author: User [fk: author_id];
                has_many reactions: LimitedReaction [fk: note_id];
            }

            aggregates {
                reactions_count: Option<i64> = count(reactions);
            }

            actions {
                create create { primary; accept [author_id, body]; }
                read read {
                    primary;
                    prepare limit(2);
                }
                read shifted {
                    prepare offset(1);
                }
            }
        }
    }
}

pub mod limited_reaction {
    use super::limited_note::LimitedNote;
    use super::*;

    resource! {
        LimitedReaction {
            table "tnl_limited_reactions";

            attributes {
                id: Uuid [pk];
                note_id: Uuid;
            }

            relationships {
                belongs_to note: LimitedNote [fk: note_id];
            }

            actions {
                create create { primary; accept [note_id]; }
                read read { primary; }
            }
        }
    }
}

pub mod comp_order {
    use super::comp_item::CompItem;
    use super::*;

    resource! {
        CompOrder {
            table "tnl_comp_orders";

            attributes {
                id: Uuid [pk];
                org_id: Uuid;
                order_no: i64;
                label: String;
            }

            relationships {
                has_many items: CompItem [fk: [org_id, order_no], references: [org_id, order_no]];
            }

            identities {
                identity org_order: [org_id, order_no];
            }

            actions {
                create create { primary; accept [org_id, order_no, label]; }
                read read { primary; }
            }
        }
    }
}

pub mod comp_item {
    use super::comp_order::CompOrder;
    use super::comp_product::CompProduct;
    use super::*;

    resource! {
        CompItem {
            table "tnl_comp_items";

            attributes {
                id: Uuid [pk];
                org_id: Uuid;
                order_no: i64;
                product_id: Uuid;
                qty: i64;
            }

            relationships {
                belongs_to order: CompOrder [fk: [org_id, order_no], references: [org_id, order_no]];
                belongs_to product: CompProduct [fk: product_id];
            }

            actions {
                create create { primary; accept [org_id, order_no, product_id, qty]; }
                read read {
                    primary;
                    prepare after_action(comp_item_after_read);
                }
            }
        }
    }
}

pub mod comp_product {
    use super::*;

    resource! {
        CompProduct {
            table "tnl_comp_products";

            attributes {
                id: Uuid [pk];
                sku: String;
            }

            actions {
                create create { primary; accept [sku]; }
                read read { primary; }
            }
        }
    }
}

pub mod truck {
    use super::*;

    resource! {
        Truck {
            table "tnl_trucks";

            attributes {
                id: Uuid [pk];
                cargo: String;
            }

            actions {
                create create { primary; accept [cargo]; }
                read read { primary; }
                // Update action named `load` generates `fn load_on(&self, ctx)` with no
                // collision now that inherent `R::load_on` has been removed (SF7).
                update load { accept [cargo]; }
            }
        }
    }
}

pub mod dock {
    use super::*;

    resource! {
        Dock {
            table "tnl_docks";

            attributes {
                id: Uuid [pk];
                // Attribute named `load_on` generates `pub const load_on` with no
                // collision now that inherent `R::load_on` has been removed (SF7).
                load_on: Option<String>;
            }

            actions {
                create create { primary; accept [load_on]; }
                read read { primary; }
            }
        }
    }
}

pub mod tree_node {
    use super::*;

    resource! {
        TreeNode {
            table "tnl_tree_nodes";

            attributes {
                id: Uuid [pk];
                parent_id: Option<Uuid>;
                name: String;
            }

            relationships {
                belongs_to parent: TreeNode [fk: parent_id];
            }

            actions {
                create create { primary; accept [parent_id, name]; }
                read read { primary; }
            }
        }
    }
}

use audited_tag::AuditedTag;
use audited_task::AuditedTask;
use audited_task_tag::AuditedTaskTag;
use comp_item::CompItem;
use comp_order::CompOrder;
use comp_product::CompProduct;
use dock::Dock;
use forbidden_item::ForbiddenItem;
use limited_note::LimitedNote;
use limited_reaction::LimitedReaction;
use restricted_note::RestrictedNote;
use sec_member::SecMember;
use sec_null_fk::SecNullFk;
use sec_org::SecOrg;
use sec_project::SecProject;
use sec_task::SecTask;
use tenant_project::TenantProject;
use tenant_task::TenantTask;
use tree_node::TreeNode;
use truck::Truck;

const ALL_RESOURCES: &[&ResourceDef] = &[
    &User::DEF,
    &Chirp::DEF,
    &Like::DEF,
    &Org::DEF,
    &Project::DEF,
    &Task::DEF,
    &Comment::DEF,
    &Tag::DEF,
    &TaskTag::DEF,
    &SecMember::DEF,
    &SecOrg::DEF,
    &SecProject::DEF,
    &SecNullFk::DEF,
    &SecTask::DEF,
    &RestrictedNote::DEF,
    &ForbiddenItem::DEF,
    &TenantProject::DEF,
    &TenantTask::DEF,
    &AuditedTask::DEF,
    &AuditedTag::DEF,
    &AuditedTaskTag::DEF,
    &LimitedNote::DEF,
    &LimitedReaction::DEF,
    &CompOrder::DEF,
    &CompItem::DEF,
    &CompProduct::DEF,
    &Truck::DEF,
    &Dock::DEF,
    &TreeNode::DEF,
];

// ============================================================================
// Scenario runner (identical assertions across Memory, SQLite, and Postgres)
// ============================================================================

async fn run_all_scenarios<D: DataLayer + Clone>(data: D) {
    let counting = Counting::new(data);
    let runtime = Runtime::new(counting.clone());

    test_chirper_and_load_on(&runtime, &counting).await;
    test_three_level_nested_and_actions(&runtime, &counting).await;
    test_auth_redaction_and_tenancy(&runtime).await;
    test_review_regressions_and_edge_cases(&runtime, &counting).await;
}

async fn test_chirper_and_load_on<D: DataLayer + Clone>(
    runtime: &Runtime<Counting<D>>,
    counting: &Counting<D>,
) {
    let ctx = runtime.bootstrap();
    let alice = User::create(&ctx).handle("alice").await.unwrap();
    let bob = User::create(&ctx).handle("bob").await.unwrap();

    let c1 = Chirp::create(&ctx)
        .author_id(alice.id)
        .body("01-hello")
        .created_seq(1)
        .updated_seq(1)
        .await
        .unwrap();
    let c2 = Chirp::create(&ctx)
        .author_id(alice.id)
        .body("02-edited")
        .created_seq(1)
        .updated_seq(2)
        .await
        .unwrap();
    let c3 = Chirp::create(&ctx)
        .author_id(alice.id)
        .body("03-third")
        .created_seq(5)
        .updated_seq(5)
        .await
        .unwrap();
    let c4 = Chirp::create(&ctx)
        .author_id(bob.id)
        .body("04-bob-first")
        .created_seq(2)
        .updated_seq(3)
        .await
        .unwrap();
    let _c5 = Chirp::create(&ctx)
        .author_id(bob.id)
        .body("05-bob-second")
        .created_seq(2)
        .updated_seq(2)
        .await
        .unwrap();

    for chirp_id in [c1.id, c1.id, c2.id, c4.id, c4.id, c4.id] {
        Like::create(&ctx).chirp_id(chirp_id).await.unwrap();
    }

    // 1. Chirper's exact case in one typed query.
    counting.clear();
    let chirps = Chirp::query(&ctx)
        .aggregate(Chirp::likes_count)
        .calc(Chirp::edited)
        .load_rel_with(Chirp::author, |u| u.aggregate(User::chirps_count))
        .sort(Chirp::body)
        .all()
        .await
        .unwrap();

    assert_eq!(chirps.len(), 5);
    let summary: Vec<_> = chirps
        .iter()
        .map(|c| {
            let author = c.author.as_option().unwrap().unwrap();
            (
                c.body.as_str(),
                c.likes_count,
                c.edited,
                author.handle.as_str(),
                author.chirps_count,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("01-hello", Some(2), Some(false), "alice", Some(3)),
            ("02-edited", Some(1), Some(true), "alice", Some(3)),
            ("03-third", Some(0), Some(false), "alice", Some(3)),
            ("04-bob-first", Some(3), Some(true), "bob", Some(2)),
            ("05-bob-second", Some(0), Some(false), "bob", Some(2)),
        ]
    );
    // Batching check: 5 chirps across 2 authors -> exactly 2 queries (Chirp, User), not 1 + 5!
    assert_eq!(counting.take_reads(), vec!["Chirp", "User"]);

    // Repeated load_rel_with on the same relationship merges into a single batched load.
    counting.clear();
    let merged = Chirp::query(&ctx)
        .load_rel_with(Chirp::author, |u| u.aggregate(User::chirps_count))
        .load_rel(Chirp::author)
        .sort(Chirp::body)
        .all()
        .await
        .unwrap();
    assert_eq!(counting.take_reads(), vec!["Chirp", "User"]);
    assert_eq!(
        merged[0].author.as_option().unwrap().unwrap().chirps_count,
        Some(3)
    );

    // Reusable Load<Chirp> applied via Query::with_load AND load_on.
    let chirp_card = Load::<Chirp>::new()
        .aggregate(Chirp::likes_count)
        .calc(Chirp::edited)
        .load_rel_with(Chirp::author, |u| u.aggregate(User::chirps_count));

    let via_with_load = Chirp::query(&ctx)
        .with_load(chirp_card.clone())
        .sort(Chirp::body)
        .all()
        .await
        .unwrap();
    assert_eq!(via_with_load, chirps);

    // 2. load_on on an already-fetched Vec<Chirp>:
    //    (a) relationship-only plan -> ZERO root queries!
    let plain = Chirp::query(&ctx).sort(Chirp::body).all().await.unwrap();
    assert!(!plain[0].author.is_loaded());
    assert_eq!(plain[0].likes_count, None);

    counting.clear();
    let author_plan =
        Load::<Chirp>::new().load_rel_with(Chirp::author, |u| u.aggregate(User::chirps_count));
    let with_authors = author_plan.load_on(&ctx, plain).await.unwrap();
    assert_eq!(counting.take_reads(), vec!["User"]);
    assert_eq!(
        with_authors[0]
            .author
            .as_option()
            .unwrap()
            .unwrap()
            .chirps_count,
        Some(3)
    );
    assert_eq!(with_authors[0].likes_count, None);

    //    (b) adding root aggregates & calcs via load_on preserves already-loaded `author`!
    counting.clear();
    let hydrated = load_on(
        &ctx,
        with_authors,
        Load::new()
            .aggregate(Chirp::likes_count)
            .calc(Chirp::edited),
    )
    .await
    .unwrap();
    assert_eq!(counting.take_reads(), vec!["Chirp"]);
    assert_eq!(hydrated[0].likes_count, Some(2));
    assert_eq!(hydrated[0].edited, Some(false));
    assert_eq!(hydrated[1].edited, Some(true));
    assert_eq!(
        hydrated[0].author.as_option().unwrap().unwrap().handle,
        "alice"
    );
    assert_eq!(hydrated, chirps);

    //    (c) single-record Load::load_one, ResourceExt::load_one, and ResourceExt::load_with
    let fetched_c3 = Chirp::get(&ctx, c3.id).await.unwrap();
    let single_via_plan = chirp_card.load_one(&ctx, fetched_c3.clone()).await.unwrap();
    let single_via_ext = Chirp::load_one(&ctx, fetched_c3.clone(), chirp_card.clone())
        .await
        .unwrap();
    let single = fetched_c3.load_with(&ctx, chirp_card).await.unwrap();
    assert_eq!(single_via_plan, single);
    assert_eq!(single_via_ext, single);
    assert_eq!(single.likes_count, Some(0));
    assert_eq!(single.edited, Some(false));
    assert_eq!(
        single.author.as_option().unwrap().unwrap().chirps_count,
        Some(3)
    );

    //    (d) empty Vec -> 0 queries; invalid load name -> Error::Invalid even when empty.
    counting.clear();
    let empty = Load::<Chirp>::new()
        .load_rel(Chirp::author)
        .load_on(&ctx, Vec::new())
        .await
        .unwrap();
    assert!(empty.is_empty());
    assert!(counting.take_reads().is_empty());

    let err = Load::<Chirp>::new()
        .load_rel("no_such_rel")
        .load_on(&ctx, Vec::new())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err:?}");
}

async fn test_three_level_nested_and_actions<D: DataLayer + Clone>(
    runtime: &Runtime<Counting<D>>,
    counting: &Counting<D>,
) {
    let ctx = runtime.bootstrap();

    let org_a = Org::create(&ctx).name("Org A").await.unwrap();
    let org_b = Org::create(&ctx).name("Org B").await.unwrap();
    let org_empty = Org::create(&ctx).name("Org C (empty)").await.unwrap();

    // Org A has 4 projects (one archived, priorities 5, 10, 30, 50)
    let _p_a_low = Project::create(&ctx)
        .org_id(org_a.id)
        .title("A-low")
        .priority(5)
        .archived(false)
        .await
        .unwrap();
    let p_a_mid = Project::create(&ctx)
        .org_id(org_a.id)
        .title("A-mid")
        .priority(10)
        .archived(false)
        .await
        .unwrap();
    let p_a_high = Project::create(&ctx)
        .org_id(org_a.id)
        .title("A-high")
        .priority(30)
        .archived(false)
        .await
        .unwrap();
    let _p_a_arch = Project::create(&ctx)
        .org_id(org_a.id)
        .title("A-archived")
        .priority(50)
        .archived(true)
        .await
        .unwrap();

    // Org B has 2 projects (priorities 15, 25)
    let p_b_1 = Project::create(&ctx)
        .org_id(org_b.id)
        .title("B-1")
        .priority(15)
        .archived(false)
        .await
        .unwrap();
    let p_b_2 = Project::create(&ctx)
        .org_id(org_b.id)
        .title("B-2")
        .priority(25)
        .archived(false)
        .await
        .unwrap();

    // Tasks under projects
    let t_a1 = Task::create(&ctx)
        .project_id(p_a_high.id)
        .title("T1")
        .points(4)
        .await
        .unwrap();
    let _t_a2 = Task::create(&ctx)
        .project_id(p_a_high.id)
        .title("T2")
        .points(7)
        .await
        .unwrap();
    let t_a3 = Task::create(&ctx)
        .project_id(p_a_mid.id)
        .title("T3")
        .points(3)
        .await
        .unwrap();
    let t_b1 = Task::create(&ctx)
        .project_id(p_b_2.id)
        .title("TB1")
        .points(5)
        .await
        .unwrap();
    let _t_b2 = Task::create(&ctx)
        .project_id(p_b_1.id)
        .title("TB2")
        .points(2)
        .await
        .unwrap();

    // Comments on tasks
    for (task_id, body) in [
        (t_a1.id, "c1"),
        (t_a1.id, "c2"),
        (t_a3.id, "c3"),
        (t_b1.id, "c4"),
    ] {
        Comment::create(&ctx)
            .task_id(task_id)
            .body(body)
            .await
            .unwrap();
    }

    // M2M tags on tasks
    let tag_rust = Tag::create(&ctx).name("rust").await.unwrap();
    let tag_db = Tag::create(&ctx).name("db").await.unwrap();
    for (task_id, tag_id) in [
        (t_a1.id, tag_rust.id),
        (t_a1.id, tag_db.id),
        (t_b1.id, tag_rust.id),
    ] {
        TaskTag::create(&ctx)
            .task_id(task_id)
            .tag_id(tag_id)
            .await
            .unwrap();
    }

    // 3-level (+ 4th M2M level) nested load:
    // Org -> projects (filtered priority >= 10, sorted priority desc, limit 2)
    //     -> tasks (sorted title asc, calc doubled, calc_with_args weighted, agg comment_count)
    //     -> tags (sorted name asc)
    counting.clear();
    let orgs = Org::query(&ctx)
        .sort(Org::name)
        .load_rel_with(Org::projects, |p| {
            p.filter(Project::priority.gte(10))
                .sort_desc(Project::priority)
                .limit(2)
                .load_rel_with(Project::tasks, |t| {
                    t.sort(Task::title)
                        .calc(Task::doubled)
                        .calc_with_args(Task::weighted, fields! { "mult" => 3_i64 })
                        .aggregate(Task::comment_count)
                        .load_rel_with(Task::tags, |tag| tag.sort(Tag::name))
                })
        })
        .all()
        .await
        .unwrap();

    assert_eq!(orgs.len(), 3);
    // Query count check: 1 Org + 1 Project + 1 Task + 1 TaskTag + 1 Tag = 5 queries total!
    assert_eq!(
        counting.take_reads(),
        vec!["Org", "Project", "Task", "TaskTag", "Tag"]
    );

    // Org A: A-high (30), A-mid (10); A-low (5) filtered out, A-archived (50) hidden by primary read
    let a_projects = orgs[0].projects.as_slice().unwrap();
    let a_titles: Vec<&str> = a_projects.iter().map(|p| p.title.as_str()).collect();
    assert_eq!(a_titles, vec!["A-high", "A-mid"]);

    let a_high_tasks = a_projects[0].tasks.as_slice().unwrap();
    assert_eq!(a_high_tasks.len(), 2);
    assert_eq!(a_high_tasks[0].title, "T1");
    assert_eq!(a_high_tasks[0].doubled, Some(8));
    assert_eq!(a_high_tasks[0].weighted, Some(12));
    assert_eq!(a_high_tasks[0].comment_count, Some(2));
    let t1_tags: Vec<&str> = a_high_tasks[0]
        .tags
        .as_slice()
        .unwrap()
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(t1_tags, vec!["db", "rust"]);

    assert_eq!(a_high_tasks[1].title, "T2");
    assert_eq!(a_high_tasks[1].doubled, Some(14));
    assert_eq!(a_high_tasks[1].weighted, Some(21));
    assert_eq!(a_high_tasks[1].comment_count, Some(0));
    assert!(a_high_tasks[1].tags.as_slice().unwrap().is_empty());

    let a_mid_tasks = a_projects[1].tasks.as_slice().unwrap();
    assert_eq!(a_mid_tasks.len(), 1);
    assert_eq!(a_mid_tasks[0].title, "T3");
    assert_eq!(a_mid_tasks[0].comment_count, Some(1));

    // Org B: B-2 (25), B-1 (15)
    let b_projects = orgs[1].projects.as_slice().unwrap();
    let b_titles: Vec<&str> = b_projects.iter().map(|p| p.title.as_str()).collect();
    assert_eq!(b_titles, vec!["B-2", "B-1"]);
    let tb1 = &b_projects[0].tasks.as_slice().unwrap()[0];
    assert_eq!(tb1.title, "TB1");
    assert_eq!(tb1.doubled, Some(10));
    assert_eq!(tb1.weighted, Some(15));
    assert_eq!(tb1.comment_count, Some(1));
    assert_eq!(tb1.tags.as_slice().unwrap()[0].name, "rust");

    // Org C: empty
    assert!(orgs[2].projects.as_slice().unwrap().is_empty());

    // Per-parent offset + limit (verifies lateral join parity on Postgres vs SQLite/Memory)
    let paged = Org::query(&ctx)
        .sort(Org::name)
        .load_rel_with(Org::projects, |p| {
            p.sort_desc(Project::priority).offset(1).limit(1)
        })
        .all()
        .await
        .unwrap();
    let paged_titles: Vec<Vec<&str>> = paged
        .iter()
        .map(|o| {
            o.projects
                .as_slice()
                .unwrap()
                .iter()
                .map(|p| p.title.as_str())
                .collect()
        })
        .collect();
    assert_eq!(paged_titles, vec![vec!["A-mid"], vec!["B-1"], vec![]]);

    // Explicit destination read action (`with_archived` bypasses primary read's archived == false)
    let with_arch = Org::query(&ctx)
        .filter(Org::id.eq(org_a.id))
        .load_rel_with(Org::projects, |p| {
            p.action("with_archived").sort_desc(Project::priority)
        })
        .one()
        .await
        .unwrap();
    let arch_titles: Vec<&str> = with_arch
        .projects
        .as_slice()
        .unwrap()
        .iter()
        .map(|p| p.title.as_str())
        .collect();
    assert_eq!(arch_titles, vec!["A-archived", "A-high", "A-mid", "A-low"]);

    // Explicit destination read action with arguments AND after_action preparation
    let seen_before_floor = PROJECT_AFTER_READ_ORGS
        .lock()
        .unwrap()
        .iter()
        .filter(|id| **id == org_a.id || **id == org_b.id)
        .count();
    let floored = Org::query(&ctx)
        .sort(Org::name)
        .load_rel_with(Org::projects, |p| {
            p.action("by_floor")
                .argument("floor", 20_i64)
                .sort_desc(Project::priority)
        })
        .all()
        .await
        .unwrap();
    let seen_after_floor = PROJECT_AFTER_READ_ORGS
        .lock()
        .unwrap()
        .iter()
        .filter(|id| **id == org_a.id || **id == org_b.id)
        .count();
    assert_eq!(seen_after_floor - seen_before_floor, 2);
    let floored_titles: Vec<Vec<&str>> = floored
        .iter()
        .map(|o| {
            o.projects
                .as_slice()
                .unwrap()
                .iter()
                .map(|p| p.title.as_str())
                .collect()
        })
        .collect();
    assert_eq!(
        floored_titles,
        vec![vec!["[ok] A-high"], vec!["[ok] B-2"], vec![]]
    );

    // after_action failure propagates from nested load
    let after_err = Org::query(&ctx)
        .load_rel_with(Org::projects, |p| {
            p.action("by_floor").argument("fail", true)
        })
        .all()
        .await
        .unwrap_err();
    assert!(matches!(after_err, Error::Invalid(_)), "{after_err:?}");

    // Unknown action on nested load fails eagerly
    let unknown_act = Org::query(&ctx)
        .load_rel_with(Org::projects, |p| p.action("does_not_exist"))
        .all()
        .await
        .unwrap_err();
    assert!(
        matches!(unknown_act, Error::UnknownAction { .. }),
        "{unknown_act:?}"
    );

    // SF3: `after_action` runs consistently with an empty slice when 0 destination rows match,
    // whether unpaged or paged (lateral join on Postgres vs in-memory grouping on SQLite/Memory).
    for paged_mode in [false, true] {
        let calls_before = PROJECT_AFTER_READ_CALLS.load(Ordering::SeqCst);
        let empty_ok = Org::query(&ctx)
            .filter(Org::id.eq(org_empty.id))
            .load_rel_with(Org::projects, |p| {
                let p = p.action("by_floor");
                if paged_mode { p.limit(2) } else { p }
            })
            .all()
            .await
            .unwrap();
        assert!(empty_ok[0].projects.as_slice().unwrap().is_empty());
        assert!(
            PROJECT_AFTER_READ_CALLS.load(Ordering::SeqCst) > calls_before,
            "after_action must run even with 0 matched destination rows (paged={paged_mode})"
        );

        let empty_err = Org::query(&ctx)
            .filter(Org::id.eq(org_empty.id))
            .load_rel_with(Org::projects, |p| {
                let p = p.action("by_floor").argument("fail", true);
                if paged_mode { p.limit(2) } else { p }
            })
            .all()
            .await
            .unwrap_err();
        assert!(
            matches!(empty_err, Error::Invalid(_)),
            "after_action error on 0 rows must propagate identically (paged={paged_mode}): {empty_err:?}"
        );
    }

    // SF4: `Query::with_load` and `Query::action` apply argument defaults just like `load_rel_with`.
    let via_with_load = Project::query(&ctx)
        .with_load(Load::new().action("by_floor").sort(Project::title))
        .all()
        .await
        .unwrap();
    assert_eq!(via_with_load.len(), 5);
    assert_eq!(
        Project::query(&ctx)
            .action("by_floor")
            .count()
            .await
            .unwrap(),
        5
    );

    // SF6: Merging loads replaces arguments when switching actions, AND deduplicates sorts.
    let plan_by_title = Load::<Org>::new()
        .sort(Org::name)
        .load_rel_with(Org::projects, |p| {
            p.action("by_title")
                .argument("title", "A-high")
                .sort_desc(Project::priority)
        });
    let plan_with_archived = Load::<Org>::new()
        .sort(Org::name)
        .load_rel_with(Org::projects, |p| {
            p.action("with_archived").sort_desc(Project::priority)
        });
    let merged_plan = plan_by_title.merge(plan_with_archived);
    let merged_raw = merged_plan.clone().into_related_query();
    assert_eq!(
        merged_raw.sort.len(),
        1,
        "merging duplicate root sorts must deduplicate by field"
    );
    assert_eq!(
        merged_raw.loads[0].1.sort.len(),
        1,
        "merging duplicate nested sorts must deduplicate by field"
    );
    let merged_orgs = Org::query(&ctx)
        .filter(Org::id.eq(org_a.id))
        .sort(Org::name)
        .with_load(merged_plan)
        .all()
        .await
        .unwrap();
    let merged_titles: Vec<&str> = merged_orgs[0]
        .projects
        .as_slice()
        .unwrap()
        .iter()
        .map(|p| p.title.as_str())
        .collect();
    assert_eq!(
        merged_titles,
        vec!["A-archived", "A-high", "A-mid", "A-low"],
        "switching action during merge must not leak previous action's arguments"
    );

    // N1: `has_one` caps to 1 row per parent BEFORE `after_read` and nested loads even without `.limit(1)`.
    let seen_before_latest = PROJECT_AFTER_READ_ORGS
        .lock()
        .unwrap()
        .iter()
        .filter(|id| **id == org_a.id || **id == org_b.id)
        .count();
    let with_latest = Org::query(&ctx)
        .sort(Org::name)
        .load_rel_with(Org::latest_project, |p| {
            p.action("by_floor")
                .sort_desc(Project::priority)
                .load_rel_with(Project::tasks, |t| t.sort(Task::title))
        })
        .all()
        .await
        .unwrap();
    let latest_titles: Vec<Option<&str>> = with_latest
        .iter()
        .map(|o| {
            o.latest_project
                .as_option()
                .unwrap()
                .map(|p| p.title.as_str())
        })
        .collect();
    assert_eq!(
        latest_titles,
        vec![Some("[ok] A-high"), Some("[ok] B-2"), None]
    );
    let seen_after_latest = PROJECT_AFTER_READ_ORGS
        .lock()
        .unwrap()
        .iter()
        .filter(|id| **id == org_a.id || **id == org_b.id)
        .count();
    assert_eq!(
        seen_after_latest - seen_before_latest,
        2,
        "has_one must cap to 1 row per parent before after_read (2 rows, not all 5 projects)"
    );
    assert_eq!(
        with_latest[0]
            .latest_project
            .as_option()
            .unwrap()
            .unwrap()
            .tasks
            .as_slice()
            .unwrap()
            .len(),
        2
    );
}

async fn test_auth_redaction_and_tenancy<D: DataLayer + Clone>(runtime: &Runtime<Counting<D>>) {
    let sys = runtime.bootstrap();
    let owner_id = Uuid::new_v4();
    let other_id = Uuid::new_v4();
    let admin_id = Uuid::new_v4();

    let owner_actor = Actor::new(owner_id).with_attr("role", "member");
    let other_actor = Actor::new(other_id).with_attr("role", "member");
    let admin_actor = Actor::new(admin_id).with_attr("role", "admin");

    SecMember::create(&sys)
        .id(owner_id)
        .name("Owner Alice")
        .await
        .unwrap();
    SecMember::create(&sys)
        .id(other_id)
        .name("Other Bob")
        .await
        .unwrap();

    let pub_org = SecOrg::create(&sys)
        .owner_id(owner_id)
        .name("Public Org")
        .public(true)
        .internal_code("ORG-SECRET-PUB")
        .await
        .unwrap();
    let _priv_org = SecOrg::create(&sys)
        .owner_id(owner_id)
        .name("Private Org")
        .public(false)
        .internal_code("ORG-SECRET-PRIV")
        .await
        .unwrap();

    // Under Public Org: one public project (low risk) + one private project (owner-only) + one public high-risk project
    let pub_proj_low = SecProject::create(&sys)
        .org_id(pub_org.id)
        .owner_id(owner_id)
        .title("P1-public-low-risk")
        .public(true)
        .secret_code("PROJ-SECRET-1")
        .api_token("tok-low-risk")
        .risk_level(2) // risk_score = 20 < 50 -> api_token readable
        .vault_key("vault-1")
        .await
        .unwrap();
    let _pub_proj_high = SecProject::create(&sys)
        .org_id(pub_org.id)
        .owner_id(owner_id)
        .title("P2-public-high-risk")
        .public(true)
        .secret_code("PROJ-SECRET-2")
        .api_token("tok-high-risk")
        .risk_level(8) // risk_score = 80 >= 50 -> api_token redacted for non-admin
        .vault_key("vault-2")
        .await
        .unwrap();
    let _priv_proj = SecProject::create(&sys)
        .org_id(pub_org.id)
        .owner_id(owner_id)
        .title("P3-private")
        .public(false)
        .secret_code("PROJ-SECRET-3")
        .api_token("tok-priv")
        .risk_level(1)
        .vault_key("vault-3")
        .await
        .unwrap();

    // Tasks under P1: one public + one private
    SecTask::create(&sys)
        .project_id(pub_proj_low.id)
        .owner_id(owner_id)
        .title("T1-public")
        .public(true)
        .secret_note("TASK-SECRET-1")
        .points(10)
        .await
        .unwrap();
    SecTask::create(&sys)
        .project_id(pub_proj_low.id)
        .owner_id(owner_id)
        .title("T2-private")
        .public(false)
        .secret_note("TASK-SECRET-2")
        .points(20)
        .await
        .unwrap();

    RestrictedNote::create(&sys)
        .org_id(pub_org.id)
        .body("eyes only")
        .await
        .unwrap();
    ash_core::create::<ForbiddenItem, _>(
        &sys,
        "create",
        fields! { "org_id" => pub_org.id, "secret" => "no read policy" },
    )
    .await
    .unwrap();

    let tree_plan =
        Load::<SecOrg>::new()
            .sort(SecOrg::name)
            .load_rel_with(SecOrg::sec_projects, |p| {
                p.sort(SecProject::title)
                    .load_rel(SecProject::owner)
                    .load_rel_with(SecProject::sec_tasks, |t| {
                        t.sort(SecTask::title).calc(SecTask::bonus_calc)
                    })
            });

    // 1. Non-owner member: read policies filter at all 3 depths, field policies redact at all 3 depths.
    let other_ctx = runtime.bind(Some(other_actor.clone()), None);
    let other_orgs = SecOrg::query(&other_ctx)
        .with_load(tree_plan.clone())
        .all()
        .await
        .unwrap();
    assert_eq!(other_orgs.len(), 1);
    assert_eq!(other_orgs[0].name, "Public Org");
    assert_eq!(other_orgs[0].internal_code, Guarded::Forbidden);

    let other_projs = other_orgs[0].sec_projects.as_slice().unwrap();
    let other_proj_titles: Vec<&str> = other_projs.iter().map(|p| p.title.as_str()).collect();
    assert_eq!(
        other_proj_titles,
        vec!["P1-public-low-risk", "P2-public-high-risk"]
    );
    // Depth 1 field-policy redaction + unrequested calc not loaded + hidden FK traversal:
    assert_eq!(other_projs[0].secret_code, Guarded::Forbidden);
    assert_eq!(other_projs[0].api_token.as_deref(), Some("tok-low-risk"));
    assert_eq!(other_projs[0].risk_score, None);
    assert_eq!(other_projs[0].vault_key, None); // sensitive attribute redacted!
    assert_eq!(other_projs[0].owner_id, Guarded::Forbidden); // FK hidden...
    assert_eq!(
        other_projs[0].owner.as_option().unwrap().unwrap().name,
        "Owner Alice" // ...yet nested `owner` relationship STILL loads through it!
    );

    assert_eq!(other_projs[1].secret_code, Guarded::Forbidden);
    assert_eq!(other_projs[1].api_token, None); // risk_level=8 >= 5 -> redacted!
    assert_eq!(other_projs[1].risk_score, None);

    // Depth 2 read-policy filtering & field-policy redaction:
    let other_tasks = other_projs[0].sec_tasks.as_slice().unwrap();
    assert_eq!(other_tasks.len(), 1);
    assert_eq!(other_tasks[0].title, "T1-public");
    assert_eq!(other_tasks[0].secret_note, Guarded::Forbidden);
    assert_eq!(other_tasks[0].bonus_calc, None); // admin-only calc redacted!

    // 2. Owner sees own private records & own guarded fields, still cannot see admin-only fields.
    let owner_ctx = runtime.bind(Some(owner_actor), None);
    let owner_orgs = SecOrg::query(&owner_ctx)
        .with_load(tree_plan.clone())
        .all()
        .await
        .unwrap();
    assert_eq!(owner_orgs.len(), 2);
    assert_eq!(owner_orgs[1].name, "Public Org");
    assert_eq!(
        owner_orgs[1].internal_code,
        Guarded::Value("ORG-SECRET-PUB".into())
    );
    let owner_projs = owner_orgs[1].sec_projects.as_slice().unwrap();
    assert_eq!(owner_projs.len(), 3); // sees P3-private too
    assert_eq!(
        owner_projs[0].secret_code,
        Guarded::Value("PROJ-SECRET-1".into())
    );
    let owner_tasks = owner_projs[0].sec_tasks.as_slice().unwrap();
    assert_eq!(owner_tasks.len(), 2); // sees T2-private too
    assert_eq!(
        owner_tasks[0].secret_note,
        Guarded::Value("TASK-SECRET-1".into())
    );
    assert_eq!(owner_tasks[0].bonus_calc, None); // still admin-only

    // 3. Admin sees everything across all 3 depths.
    let admin_ctx = runtime.bind(Some(admin_actor), None);
    let admin_orgs = SecOrg::query(&admin_ctx)
        .with_load(tree_plan.clone().load_rel(SecOrg::restricted_notes))
        .all()
        .await
        .unwrap();
    assert_eq!(admin_orgs.len(), 2);
    assert_eq!(admin_orgs[1].restricted_notes.as_slice().unwrap().len(), 1);
    let admin_projs = admin_orgs[1].sec_projects.as_slice().unwrap();
    assert_eq!(admin_projs[1].api_token.as_deref(), Some("tok-high-risk"));
    assert_eq!(admin_projs[0].owner_id, Guarded::Value(owner_id));
    let admin_tasks = admin_projs[0].sec_tasks.as_slice().unwrap();
    assert_eq!(admin_tasks[0].bonus_calc, Some(50));

    // 4a. Nested read policy that statically forbids the actor (whatever the records are)
    // returns `Error::Forbidden`, matching Ash's `no_filter_static_forbidden_reads?: true`.
    let restricted_err = SecOrg::query(&other_ctx)
        .load_rel(SecOrg::restricted_notes)
        .all()
        .await
        .unwrap_err();
    assert!(
        matches!(restricted_err, Error::Forbidden),
        "static forbidden related read must return Error::Forbidden, got {restricted_err:?}"
    );

    // 4a-ii. SF9: Relationship field_policy (`hidden_projects`) hides related rows for non-admin
    // even when destination rows are readable, on BOTH `Query` and `load_on`.
    let hidden_rel_other = SecOrg::query(&other_ctx)
        .load_rel(SecOrg::hidden_projects)
        .load_rel(SecOrg::hidden_forbidden_items)
        .all()
        .await
        .unwrap();
    assert!(
        hidden_rel_other[0]
            .hidden_projects
            .as_slice()
            .unwrap()
            .is_empty(),
        "relationship field_policy must hide hidden_projects from non-admin"
    );
    assert!(
        hidden_rel_other[0]
            .hidden_forbidden_items
            .as_slice()
            .unwrap()
            .is_empty(),
        "parent-hidden relationship must not leak destination Forbidden error"
    );
    let hidden_rel_admin = SecOrg::query(&admin_ctx)
        .sort(SecOrg::name)
        .load_rel(SecOrg::hidden_projects)
        .all()
        .await
        .unwrap();
    assert_eq!(
        hidden_rel_admin[1]
            .hidden_projects
            .as_slice()
            .unwrap()
            .len(),
        3
    );
    let plain_other_orgs = SecOrg::query(&other_ctx).all().await.unwrap();
    let load_on_hidden = Load::<SecOrg>::new()
        .load_rel(SecOrg::hidden_projects)
        .load_rel(SecOrg::hidden_forbidden_items)
        .load_on(&other_ctx, plain_other_orgs.clone())
        .await
        .unwrap();
    assert!(
        load_on_hidden[0]
            .hidden_projects
            .as_slice()
            .unwrap()
            .is_empty()
    );
    assert!(
        load_on_hidden[0]
            .hidden_forbidden_items
            .as_slice()
            .unwrap()
            .is_empty()
    );

    // 4a-iii. SF9: Destination with NO read policy propagates `Error::Forbidden` on `Query` and `load_on`.
    let forbidden_query_err = SecOrg::query(&other_ctx)
        .load_rel(SecOrg::forbidden_items)
        .all()
        .await
        .unwrap_err();
    assert!(
        matches!(forbidden_query_err, Error::Forbidden),
        "expected Error::Forbidden, got {forbidden_query_err:?}"
    );
    let forbidden_load_on_err = Load::<SecOrg>::new()
        .load_rel(SecOrg::forbidden_items)
        .load_on(&other_ctx, plain_other_orgs)
        .await
        .unwrap_err();
    assert!(
        matches!(forbidden_load_on_err, Error::Forbidden),
        "expected Error::Forbidden from load_on, got {forbidden_load_on_err:?}"
    );

    // 4b. Loading a tenant-scoped nested relationship without a tenant fails closed (`TenantRequired`).
    let missing_tenant = SecOrg::query(&other_ctx)
        .load_rel(SecOrg::tenant_tasks)
        .all()
        .await
        .unwrap_err();
    assert!(
        matches!(missing_tenant, Error::TenantRequired { .. }),
        "{missing_tenant:?}"
    );

    // 4c. SF2: Null source FKs still run destination authorization, tenancy, and client-filter
    // validation so hidden FKs cannot be probed via a nullness oracle.
    SecNullFk::create(&sys)
        .title("all-null-sponsor")
        .await
        .unwrap();
    let null_fk_tenant_err = SecNullFk::query(&other_ctx)
        .load_rel(SecNullFk::tenant_sponsor)
        .all()
        .await
        .unwrap_err();
    assert!(
        matches!(null_fk_tenant_err, Error::TenantRequired { .. }),
        "all-NULL FK to tenant destination must still fail TenantRequired: {null_fk_tenant_err:?}"
    );
    let null_fk_forbidden_err = SecNullFk::query(&other_ctx)
        .load_rel(SecNullFk::forbidden_sponsor)
        .all()
        .await
        .unwrap_err();
    assert!(
        matches!(null_fk_forbidden_err, Error::Forbidden),
        "all-NULL FK to forbidden destination must still fail Forbidden: {null_fk_forbidden_err:?}"
    );
    let null_fk_client_err = SecNullFk::query(&other_ctx)
        .load_rel_with(SecNullFk::parent_project, |p| {
            p.filter(ClientExpr::new(Filter::eq("vault_key", "x")).into_filter())
        })
        .all()
        .await
        .unwrap_err();
    assert!(
        matches!(null_fk_client_err, Error::Invalid(_)),
        "all-NULL FK must still reject sensitive client filters: {null_fk_client_err:?}"
    );
    let null_fk_ok = SecNullFk::query(&other_ctx)
        .load_rel(SecNullFk::optional_sponsor)
        .all()
        .await
        .unwrap();
    assert_eq!(null_fk_ok[0].optional_sponsor.as_option().unwrap(), None);

    // 5. load_on recovers a field-policy hidden FK on already-fetched SecProject records!
    let fetched_projs = SecProject::query(&other_ctx)
        .sort(SecProject::title)
        .all()
        .await
        .unwrap();
    assert_eq!(fetched_projs[0].owner_id, Guarded::Forbidden);
    let loaded_projs = Load::<SecProject>::new()
        .load_rel(SecProject::owner)
        .load_on(&other_ctx, fetched_projs.clone())
        .await
        .unwrap();
    assert_eq!(loaded_projs[0].owner_id, Guarded::Forbidden);
    assert_eq!(
        loaded_projs[0].owner.as_option().unwrap().unwrap().name,
        "Owner Alice"
    );

    // 5b. SF5 + #84: Explicit root `action("admin_only")` on a relationship-only `load_on`
    // forces re-select through `admin_only`. Because `admin_only` statically forbids non-admin,
    // `load_on` returns `Error::Forbidden` for non-admin while admin succeeds.
    let denied_by_action = Load::<SecProject>::new()
        .action("admin_only")
        .load_rel(SecProject::owner)
        .load_on(&other_ctx, fetched_projs.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(denied_by_action, Error::Forbidden),
        "non-admin re-select through statically forbidden admin_only must return Error::Forbidden, got {denied_by_action:?}"
    );
    let allowed_by_action = Load::<SecProject>::new()
        .action("admin_only")
        .load_rel(SecProject::owner)
        .load_on(&admin_ctx, fetched_projs)
        .await
        .unwrap();
    assert_eq!(
        allowed_by_action[0]
            .owner
            .as_option()
            .unwrap()
            .unwrap()
            .name,
        "Owner Alice"
    );

    // 6. Client-originated filter referencing a sensitive (non-public) field is rejected at nested depth.
    let client_err = SecOrg::query(&other_ctx)
        .load_rel_with(SecOrg::sec_projects, |p| {
            p.filter(ClientExpr::new(Filter::eq("vault_key", "vault-1")).into_filter())
        })
        .all()
        .await
        .unwrap_err();
    assert!(matches!(client_err, Error::Invalid(_)), "{client_err:?}");

    // 7. Multitenancy holds at every nested depth.
    let tenant_a = runtime.bind(None, Some("tenant-a".into()));
    let tenant_b = runtime.bind(None, Some("tenant-b".into()));
    let tp_a = TenantProject::create(&tenant_a)
        .title("Alpha")
        .await
        .unwrap();
    let tp_b = TenantProject::create(&tenant_b)
        .title("Beta")
        .await
        .unwrap();
    TenantTask::create(&tenant_a)
        .project_id(tp_a.id)
        .title("A-task")
        .await
        .unwrap();
    // Even if another tenant's task pointed at tp_a.id, tenant_a's nested load never sees it.
    TenantTask::create(&tenant_b)
        .project_id(tp_a.id)
        .title("B-intruder")
        .await
        .unwrap();
    TenantTask::create(&tenant_b)
        .project_id(tp_b.id)
        .title("B-task")
        .await
        .unwrap();

    let a_loaded = TenantProject::query(&tenant_a)
        .load_rel_with(TenantProject::tasks, |t| t.sort(TenantTask::title))
        .all()
        .await
        .unwrap();
    assert_eq!(a_loaded.len(), 1);
    let a_task_titles: Vec<&str> = a_loaded[0]
        .tasks
        .as_slice()
        .unwrap()
        .iter()
        .map(|t| t.title.as_str())
        .collect();
    assert_eq!(a_task_titles, vec!["A-task"]);
}

async fn test_review_regressions_and_edge_cases<D: DataLayer + Clone>(
    runtime: &Runtime<Counting<D>>,
    counting: &Counting<D>,
) {
    let sys = runtime.bootstrap();
    let member = Actor::new(Uuid::new_v4()).with_attr("role", "member");
    let admin = Actor::new(Uuid::new_v4()).with_attr("role", "admin");
    let member_ctx = runtime.bind(Some(member), None);
    let admin_ctx = runtime.bind(Some(admin), None);

    // ------------------------------------------------------------------------
    // B1 + N2 + SF9: M2M join authorization, `after_action` hooks on BOTH unpaged
    // and paged M2M (Postgres lateral fallback parity!), and destination dedup (N2).
    // ------------------------------------------------------------------------
    let at1 = AuditedTask::create(&sys).title("AT1").await.unwrap();
    let at2 = AuditedTask::create(&sys).title("AT2").await.unwrap();
    let at_reject = AuditedTask::create(&sys).title("AT-reject").await.unwrap();

    let shared_tag = AuditedTag::create(&sys).name("01-shared").await.unwrap();
    let hidden_tag = AuditedTag::create(&sys).name("02-hidden").await.unwrap();
    let extra_tag = AuditedTag::create(&sys).name("03-extra").await.unwrap();

    // Both AT1 and AT2 link to `shared_tag` (tests N2 deduplication!).
    AuditedTaskTag::create(&sys)
        .task_id(at1.id)
        .tag_id(shared_tag.id)
        .visible(true)
        .mode("ok")
        .await
        .unwrap();
    AuditedTaskTag::create(&sys)
        .task_id(at1.id)
        .tag_id(hidden_tag.id)
        .visible(false) // hidden by join read policy from non-admin
        .mode("ok")
        .await
        .unwrap();
    AuditedTaskTag::create(&sys)
        .task_id(at1.id)
        .tag_id(extra_tag.id)
        .visible(true)
        .mode("ok")
        .await
        .unwrap();
    AuditedTaskTag::create(&sys)
        .task_id(at2.id)
        .tag_id(shared_tag.id)
        .visible(true)
        .mode("ok")
        .await
        .unwrap();
    // AT-reject has a join row that causes `audited_join_after_read` to reject!
    AuditedTaskTag::create(&sys)
        .task_id(at_reject.id)
        .tag_id(shared_tag.id)
        .visible(true)
        .mode("reject")
        .await
        .unwrap();

    // Unpaged & paged M2M: join read policy hides `hidden_tag` from member, shows to admin;
    // join `after_action` hook runs on BOTH unpaged AND paged M2M; and `AuditedTag`'s
    // `after_action` sees `shared_tag` ONCE (count == 1), not duplicated per task!
    for paged_mode in [false, true] {
        let member_tasks = AuditedTask::query(&member_ctx)
            .filter(Filter::in_list("id", [at1.id, at2.id]))
            .sort(AuditedTask::title)
            .load_rel_with(AuditedTask::tags, |t| {
                let t = t.sort(AuditedTag::name);
                if paged_mode { t.limit(1) } else { t }
            })
            .all()
            .await
            .unwrap();
        let at1_tags: Vec<&str> = member_tasks[0]
            .tags
            .as_slice()
            .unwrap()
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        let at2_tags: Vec<&str> = member_tasks[1]
            .tags
            .as_slice()
            .unwrap()
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        if paged_mode {
            assert_eq!(at1_tags, vec!["01-shared"]);
            assert_eq!(at2_tags, vec!["01-shared"]);
        } else {
            assert_eq!(at1_tags, vec!["01-shared", "03-extra"]);
            assert_eq!(at2_tags, vec!["01-shared"]);
        }
        assert!(
            AUDITED_JOIN_SEEN_TASKS.lock().unwrap().contains(&at1.id),
            "join after_action must run (paged={paged_mode})"
        );
        // N2: every time `audited_tag_after_read` saw `shared_tag.id`, it saw it ONCE (not 2x).
        let tag_counts: Vec<usize> = AUDITED_TAG_SEEN_COUNTS
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| *id == shared_tag.id)
            .map(|(_, c)| *c)
            .collect();
        assert!(!tag_counts.is_empty());
        assert!(
            tag_counts.iter().all(|&c| c == 1),
            "M2M destination row must be deduplicated before after_read (paged={paged_mode}): {tag_counts:?}"
        );

        // B1: Join `after_action` error MUST propagate on BOTH unpaged AND paged M2M on Postgres too!
        let reject_err = AuditedTask::query(&member_ctx)
            .filter(AuditedTask::id.eq(at_reject.id))
            .load_rel_with(AuditedTask::tags, |t| {
                let t = t.sort(AuditedTag::name);
                if paged_mode { t.limit(1) } else { t }
            })
            .all()
            .await
            .unwrap_err();
        assert!(
            matches!(reject_err, Error::Invalid(ref msg) if msg.contains("join after_action refused")),
            "paged={paged_mode} M2M must run join after_action and propagate errors: {reject_err:?}"
        );
    }

    // Admin sees `02-hidden` through join read policy (including with offset(1).limit(1)).
    let admin_paged = AuditedTask::query(&admin_ctx)
        .filter(AuditedTask::id.eq(at1.id))
        .load_rel_with(AuditedTask::tags, |t| {
            t.sort(AuditedTag::name).offset(1).limit(1)
        })
        .one()
        .await
        .unwrap();
    assert_eq!(admin_paged.tags.as_slice().unwrap()[0].name, "02-hidden");

    // ------------------------------------------------------------------------
    // B2: `load_on` clears root read action's `prepare limit` / `prepare offset`
    // during PK re-select so no records are dropped or nulled.
    // ------------------------------------------------------------------------
    let note_author = User::create(&sys).handle("note-author").await.unwrap();
    let n1 = LimitedNote::create(&sys)
        .author_id(note_author.id)
        .body("N1")
        .await
        .unwrap();
    let n2 = LimitedNote::create(&sys)
        .author_id(note_author.id)
        .body("N2")
        .await
        .unwrap();
    let n3 = LimitedNote::create(&sys)
        .author_id(note_author.id)
        .body("N3")
        .await
        .unwrap();
    LimitedReaction::create(&sys).note_id(n1.id).await.unwrap();
    LimitedReaction::create(&sys).note_id(n3.id).await.unwrap();
    LimitedReaction::create(&sys).note_id(n3.id).await.unwrap();

    // Primary read has `prepare limit(2)`, yet `load_on` with 3 records hydrates ALL 3!
    let note_plan = Load::<LimitedNote>::new()
        .aggregate(LimitedNote::reactions_count)
        .load_rel(LimitedNote::author);
    let hydrated_notes = note_plan
        .load_on(&sys, vec![n1.clone(), n2.clone(), n3.clone()])
        .await
        .unwrap();
    assert_eq!(hydrated_notes.len(), 3);
    assert_eq!(hydrated_notes[0].reactions_count, Some(1));
    assert_eq!(hydrated_notes[1].reactions_count, Some(0));
    assert_eq!(hydrated_notes[2].reactions_count, Some(2));
    for note in &hydrated_notes {
        assert_eq!(
            note.author.as_option().unwrap().unwrap().handle,
            "note-author"
        );
    }

    // Named read `shifted` has `prepare offset(1)`, yet `load_one` on 1 record still hydrates it!
    let shifted_note = Load::<LimitedNote>::new()
        .action("shifted")
        .aggregate(LimitedNote::reactions_count)
        .load_rel(LimitedNote::author)
        .load_one(&sys, n3)
        .await
        .unwrap();
    assert_eq!(shifted_note.reactions_count, Some(2));
    assert_eq!(
        shifted_note.author.as_option().unwrap().unwrap().handle,
        "note-author"
    );

    // ------------------------------------------------------------------------
    // SF1: Composite-key relationship loads filter groups to requested keys so
    // unrelated sibling rows sharing the first key column never run `after_read`
    // or nested loads.
    // ------------------------------------------------------------------------
    let comp_org = Uuid::new_v4();
    let prod1 = CompProduct::create(&sys).sku("SKU-1").await.unwrap();
    let prod2 = CompProduct::create(&sys).sku("SKU-2").await.unwrap();
    CompOrder::create(&sys)
        .org_id(comp_org)
        .order_no(1)
        .label("Order 1")
        .await
        .unwrap();
    CompOrder::create(&sys)
        .org_id(comp_org)
        .order_no(2)
        .label("Order 2")
        .await
        .unwrap();
    CompItem::create(&sys)
        .org_id(comp_org)
        .order_no(1)
        .product_id(prod1.id)
        .qty(10)
        .await
        .unwrap();
    CompItem::create(&sys)
        .org_id(comp_org)
        .order_no(2)
        .product_id(prod2.id)
        .qty(20)
        .await
        .unwrap();

    let order1 = CompOrder::query(&sys)
        .filter(CompOrder::org_id.eq(comp_org) & CompOrder::order_no.eq(1_i64))
        .load_rel_with(CompOrder::items, |i| i.load_rel(CompItem::product))
        .one()
        .await
        .unwrap();
    let order1_items = order1.items.as_slice().unwrap();
    assert_eq!(order1_items.len(), 1);
    assert_eq!(
        order1_items[0].product.as_option().unwrap().unwrap().sku,
        "SKU-1"
    );
    let seen_orders: Vec<i64> = COMP_ITEM_SEEN_ORDERS
        .lock()
        .unwrap()
        .iter()
        .filter(|(org, _)| *org == comp_org)
        .map(|(_, no)| *no)
        .collect();
    assert_eq!(
        seen_orders,
        vec![1],
        "composite-key load must not run after_read on unrelated sibling order_no=2"
    );

    // ------------------------------------------------------------------------
    // SF5: `load_on` edge cases — reject root filter/sort/limit/offset,
    // leave deleted records untouched during re-select, and handle duplicate PKs.
    // ------------------------------------------------------------------------
    for bad_plan in [
        Load::<Chirp>::new().filter(Chirp::body.eq("x")),
        Load::<Chirp>::new().sort(Chirp::body),
        Load::<Chirp>::new().limit(1),
        Load::<Chirp>::new().offset(1),
    ] {
        let err = bad_plan.load_on(&sys, Vec::new()).await.unwrap_err();
        assert!(
            matches!(err, Error::Invalid(_)),
            "load_on must reject root filter/sort/limit/offset: {err:?}"
        );
    }

    let del_author = User::create(&sys).handle("del-author").await.unwrap();
    let del_chirp = Chirp::create(&sys)
        .author_id(del_author.id)
        .body("will-delete")
        .created_seq(1)
        .updated_seq(1)
        .await
        .unwrap();
    let keep_chirp = Chirp::create(&sys)
        .author_id(del_author.id)
        .body("will-keep")
        .created_seq(1)
        .updated_seq(2)
        .await
        .unwrap();
    let del_like = Like::create(&sys).chirp_id(del_chirp.id).await.unwrap();
    Like::create(&sys).chirp_id(keep_chirp.id).await.unwrap();

    // Hydrate `del_chirp` BEFORE deleting it, then destroy it.
    let preloaded_del = Load::<Chirp>::new()
        .aggregate(Chirp::likes_count)
        .load_rel(Chirp::author)
        .load_one(&sys, del_chirp.clone())
        .await
        .unwrap();
    assert_eq!(preloaded_del.likes_count, Some(1));
    assert_eq!(
        preloaded_del.author.as_option().unwrap().unwrap().handle,
        "del-author"
    );
    del_like.destroy(&sys).await.unwrap();
    del_chirp.destroy(&sys).await.unwrap();

    // Re-select via `load_on`: deleted record stays untouched (not clobbered to None),
    // while surviving record (including duplicate PK copies!) is freshly hydrated.
    let after_del = Load::<Chirp>::new()
        .aggregate(Chirp::likes_count)
        .calc(Chirp::edited)
        .load_rel(Chirp::author)
        .load_on(
            &sys,
            vec![preloaded_del, keep_chirp.clone(), keep_chirp.clone()],
        )
        .await
        .unwrap();
    assert_eq!(after_del.len(), 3);
    assert_eq!(
        after_del[0].likes_count,
        Some(1),
        "deleted record's existing loaded aggregate must not be clobbered"
    );
    assert_eq!(
        after_del[0].author.as_option().unwrap().unwrap().handle,
        "del-author",
        "deleted record's existing loaded relationship must not be clobbered"
    );
    assert_eq!(after_del[1].likes_count, Some(1));
    assert_eq!(after_del[1].edited, Some(true));
    assert_eq!(after_del[2], after_del[1]);

    // ------------------------------------------------------------------------
    // SF7: No inherent `R::load_on` collision (`Truck` has `update load`, `Dock`
    // has attribute `load_on`), and `load_related` / `load_views` accept non-'static `&ResourceDef`.
    // ------------------------------------------------------------------------
    let truck = Truck::create(&sys).cargo("steel").await.unwrap();
    let updated_truck = truck.load_on(&sys).cargo("timber").await.unwrap();
    assert_eq!(updated_truck.cargo, "timber");
    let loaded_trucks = Load::<Truck>::new()
        .load_on(&sys, vec![updated_truck])
        .await
        .unwrap();
    assert_eq!(loaded_trucks.len(), 1);

    let dock = Dock::create(&sys).load_on("bay-1").await.unwrap();
    let loaded_docks = Load::<Dock>::new().load_on(&sys, vec![dock]).await.unwrap();
    assert_eq!(loaded_docks[0].load_on.as_deref(), Some("bay-1"));

    // Non-'static `&ResourceDef` compiles and executes with `load_related` and `load_views`.
    let local_def: ResourceDef = User::DEF;
    let empty_rel = load_related(&sys, &local_def, "chirps", &[]).await.unwrap();
    assert!(empty_rel.is_empty());
    let mut empty_views = Vec::new();
    load_views(
        &sys,
        &local_def,
        &mut empty_views,
        &[ViewLoad::new("chirps", RelatedQuery::default())],
    )
    .await
    .unwrap();

    // ------------------------------------------------------------------------
    // N3: `MAX_LOAD_DEPTH` parity (64 hops ok, 65 hops err) across `Query`, `load_on`,
    // and `load_views`.
    // ------------------------------------------------------------------------
    fn nested_parent_load(hops: usize) -> Load<TreeNode> {
        if hops == 0 {
            Load::new()
        } else {
            Load::new().load_rel_with(TreeNode::parent, |_| nested_parent_load(hops - 1))
        }
    }

    let ok_64 = nested_parent_load(64);
    let err_65 = nested_parent_load(65);

    counting.clear();
    assert!(
        TreeNode::query(&sys)
            .with_load(ok_64.clone())
            .all()
            .await
            .is_ok(),
        "64 relationship hops must succeed on Query"
    );
    assert!(
        ok_64.load_on(&sys, Vec::new()).await.is_ok(),
        "64 relationship hops must succeed on load_on"
    );
    let mut views_64 = Vec::new();
    assert!(
        load_views(
            &sys,
            &TreeNode::DEF,
            &mut views_64,
            &[ViewLoad::new(
                "parent",
                nested_parent_load(63).into_related_query()
            )],
        )
        .await
        .is_ok(),
        "64 relationship hops must succeed on load_views"
    );

    assert!(
        matches!(
            TreeNode::query(&sys)
                .with_load(err_65.clone())
                .all()
                .await
                .unwrap_err(),
            Error::Invalid(_)
        ),
        "65 relationship hops must fail on Query"
    );
    assert!(
        matches!(
            err_65.load_on(&sys, Vec::new()).await.unwrap_err(),
            Error::Invalid(_)
        ),
        "65 relationship hops must fail on load_on"
    );
    let mut views_65 = Vec::new();
    assert!(
        matches!(
            load_views(
                &sys,
                &TreeNode::DEF,
                &mut views_65,
                &[ViewLoad::new(
                    "parent",
                    nested_parent_load(64).into_related_query()
                )],
            )
            .await
            .unwrap_err(),
            Error::Invalid(_)
        ),
        "65 relationship hops must fail on load_views"
    );
}

#[tokio::test]
async fn typed_nested_loads_in_memory() {
    run_all_scenarios(Memory::new()).await;
}

#[tokio::test]
async fn typed_nested_loads_in_sqlite() {
    let sqlite = Sqlite::memory().await.unwrap();
    sqlite.install(ALL_RESOURCES).await.unwrap();
    run_all_scenarios(sqlite).await;
}

#[tokio::test]
async fn typed_nested_loads_in_postgres() {
    let url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgres://localhost/ash_test".into());
    let Ok(pg) = Postgres::connect(&url).await else {
        assert!(std::env::var("CI").is_err(), "CI runs Postgres");
        eprintln!("PostgreSQL not reachable; skipping test");
        return;
    };
    pg.install(ALL_RESOURCES).await.unwrap();
    let result: Result<()> = pg
        .transaction(|tx| {
            let tx = tx.clone();
            async move {
                run_all_scenarios(tx).await;
                Err(Error::Invalid("rollback typed_nested_loads fixture".into()))
            }
        })
        .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("rollback typed_nested_loads fixture")
    );
}
