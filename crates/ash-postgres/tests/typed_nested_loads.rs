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
    Actor, ClientExpr, DataLayer, Error, FieldMap, Filter, Guarded, Load, PerKey, Resource,
    ResourceDef, ResourceExt, ResourceExtension, Result, Runtime, TransactionSupport, Value,
    fields, load_on, resource,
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

static PROJECT_AFTER_READ_SEEN: AtomicUsize = AtomicUsize::new(0);

fn record_project_after_read(
    arguments: &FieldMap,
    records: &mut [ash_core::RawRecord],
) -> Result<()> {
    if arguments.get("fail") == Some(&Value::Bool(true)) {
        return Err(Error::Invalid("after_action refused".into()));
    }
    PROJECT_AFTER_READ_SEEN.fetch_add(records.len(), Ordering::SeqCst);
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

pub mod sec_org {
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
                has_many restricted_notes: RestrictedNote [fk: org_id];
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
                policy action_type(create) { authorize_if always; }
            }

            field_policies {
                field secret_code {
                    authorize_if actor_attribute_equals(role, "admin");
                    authorize_if relates_to_actor(owner_id);
                }
                field api_token {
                    authorize_if actor_attribute_equals(role, "admin");
                    authorize_if expr(risk_level < 5);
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

use restricted_note::RestrictedNote;
use sec_member::SecMember;
use sec_org::SecOrg;
use sec_project::SecProject;
use sec_task::SecTask;
use tenant_project::TenantProject;
use tenant_task::TenantTask;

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
    &SecTask::DEF,
    &RestrictedNote::DEF,
    &TenantProject::DEF,
    &TenantTask::DEF,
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
    let summary: Vec<(&str, Option<i64>, Option<bool>, &str, Option<i64>)> = chirps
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
    let with_authors = Chirp::load_on(
        &ctx,
        plain,
        Load::new().load_rel_with(Chirp::author, |u| u.aggregate(User::chirps_count)),
    )
    .await
    .unwrap();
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

    //    (c) single-record ResourceExt::load_with
    let single = Chirp::get(&ctx, c3.id)
        .await
        .unwrap()
        .load_with(&ctx, chirp_card)
        .await
        .unwrap();
    assert_eq!(single.likes_count, Some(0));
    assert_eq!(single.edited, Some(false));
    assert_eq!(
        single.author.as_option().unwrap().unwrap().chirps_count,
        Some(3)
    );

    //    (d) empty Vec -> 0 queries; invalid load name -> Error::Invalid even when empty.
    counting.clear();
    let empty = Chirp::load_on(&ctx, Vec::new(), Load::new().load_rel(Chirp::author))
        .await
        .unwrap();
    assert!(empty.is_empty());
    assert!(counting.take_reads().is_empty());

    let err = Chirp::load_on(&ctx, Vec::new(), Load::new().load_rel("no_such_rel"))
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
    let _org_empty = Org::create(&ctx).name("Org C (empty)").await.unwrap();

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
    let before = PROJECT_AFTER_READ_SEEN.load(Ordering::SeqCst);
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
    assert_eq!(PROJECT_AFTER_READ_SEEN.load(Ordering::SeqCst) - before, 2);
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

    // 4a. Nested read policy whose filter evaluates false yields empty list for non-admin.
    let filtered_notes = SecOrg::query(&other_ctx)
        .load_rel(SecOrg::restricted_notes)
        .all()
        .await
        .unwrap();
    assert!(
        filtered_notes[0]
            .restricted_notes
            .as_slice()
            .unwrap()
            .is_empty()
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

    // 5. load_on recovers a field-policy hidden FK on already-fetched SecProject records!
    let fetched_projs = SecProject::query(&other_ctx)
        .sort(SecProject::title)
        .all()
        .await
        .unwrap();
    assert_eq!(fetched_projs[0].owner_id, Guarded::Forbidden);
    let loaded_projs = SecProject::load_on(
        &other_ctx,
        fetched_projs,
        Load::new().load_rel(SecProject::owner),
    )
    .await
    .unwrap();
    assert_eq!(loaded_projs[0].owner_id, Guarded::Forbidden);
    assert_eq!(
        loaded_projs[0].owner.as_option().unwrap().unwrap().name,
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
