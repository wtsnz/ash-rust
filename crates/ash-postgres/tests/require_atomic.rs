//! Strict `require_atomic` enforcement across Memory, SQLite, Postgres, and a non-atomic
//! data layer wrapper:
//! - Updates and soft destroys with `require_atomic` (true by default) fail with
//!   `Error::MustBeAtomic` before any write, hook, callback, or notification whenever
//!   either the action or the data layer cannot run atomically.
//! - Actions with `require_atomic false` keep the read-then-write fallback.
//! - Hard destroys are not governed by `require_atomic`, matching Ash.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ash_archival::archival;
use ash_core::{
    BulkDestroyOptions, BulkTransaction, BulkUpdateOptions, ChangeContext, CustomChange, DataLayer,
    Error, FieldMap, Filter, Resource, Result, Runtime, SyncFnNotifier, TransactionSupport,
    ValidationContext, Value, destroy_dynamic_by_id, resource, update_dynamic, update_existing,
    update_existing_dynamic,
};
use ash_memory::Memory;
use ash_postgres::Postgres;
use ash_sqlite::Sqlite;
use uuid::Uuid;

static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CHANGE_FN_CALLS: AtomicUsize = AtomicUsize::new(0);
static CUSTOM_CHANGE_CALLS: AtomicUsize = AtomicUsize::new(0);
static VAL_FN_CALLS: AtomicUsize = AtomicUsize::new(0);
static BEFORE_HOOK_CALLS: AtomicUsize = AtomicUsize::new(0);
static AFTER_ACTION_CALLS: AtomicUsize = AtomicUsize::new(0);
static AFTER_TX_CALLS: AtomicUsize = AtomicUsize::new(0);

struct Counters {
    change_fn: usize,
    custom_change: usize,
    val_fn: usize,
    before_hook: usize,
    after_action: usize,
    after_tx: usize,
}

impl Counters {
    fn snapshot() -> Self {
        Self {
            change_fn: CHANGE_FN_CALLS.load(Ordering::SeqCst),
            custom_change: CUSTOM_CHANGE_CALLS.load(Ordering::SeqCst),
            val_fn: VAL_FN_CALLS.load(Ordering::SeqCst),
            before_hook: BEFORE_HOOK_CALLS.load(Ordering::SeqCst),
            after_action: AFTER_ACTION_CALLS.load(Ordering::SeqCst),
            after_tx: AFTER_TX_CALLS.load(Ordering::SeqCst),
        }
    }

    fn assert_unchanged(&self, label: &str) {
        let now = Self::snapshot();
        assert_eq!(now.change_fn, self.change_fn, "{label}: Change::Func ran");
        assert_eq!(
            now.custom_change, self.custom_change,
            "{label}: CustomChange::apply ran"
        );
        assert_eq!(now.val_fn, self.val_fn, "{label}: Validation::Func ran");
        assert_eq!(
            now.before_hook, self.before_hook,
            "{label}: before_action ran"
        );
        assert_eq!(
            now.after_action, self.after_action,
            "{label}: after_action ran"
        );
        assert_eq!(
            now.after_tx, self.after_tx,
            "{label}: after_transaction ran"
        );
    }
}

fn record_change_fn(ctx: &mut ChangeContext<'_>) -> Result<()> {
    CHANGE_FN_CALLS.fetch_add(1, Ordering::SeqCst);
    if let Some(Value::String(name)) = ctx.fields.get("name").cloned() {
        ctx.fields
            .insert("name".into(), Value::String(name.to_uppercase()));
    }
    if let Some(Value::String(title)) = ctx.fields.get("title").cloned() {
        ctx.fields
            .insert("title".into(), Value::String(title.to_uppercase()));
    }
    Ok(())
}

struct NonAtomicCustomChange;

impl CustomChange for NonAtomicCustomChange {
    fn apply(&self, ctx: &mut ChangeContext<'_>) -> Result<()> {
        CUSTOM_CHANGE_CALLS.fetch_add(1, Ordering::SeqCst);
        if let Some(Value::String(name)) = ctx.fields.get("name").cloned() {
            ctx.fields
                .insert("name".into(), Value::String(format!("custom:{name}")));
        }
        Ok(())
    }
}

static NON_ATOMIC_CHANGE: NonAtomicCustomChange = NonAtomicCustomChange;

fn record_val_fn(_ctx: &ValidationContext<'_>) -> Result<()> {
    VAL_FN_CALLS.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

fn record_before_hook(_fields: &mut FieldMap) -> Result<()> {
    BEFORE_HOOK_CALLS.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

fn record_after_action(_record: &mut ash_core::RawRecord) -> Result<()> {
    AFTER_ACTION_CALLS.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

fn record_after_tx(_res: std::result::Result<&ash_core::View, &Error>) {
    AFTER_TX_CALLS.fetch_add(1, Ordering::SeqCst);
}

mod widget {
    use super::*;

    resource! {
        Widget {
            table "req_atomic_widgets";

            attributes {
                id: Uuid [pk];
                name: String;
                count: i64 [default: 0];
                version: i64 [default: 1];
            }

            actions {
                create create { primary; accept [name, count]; }
                read read { primary; }

                update update_atomic {
                    accept [name];
                    change atomic_update(count, count + 1);
                }

                update update_func_strict {
                    accept [name];
                    change func(record_change_fn);
                    after_action record_after_action;
                    after_transaction record_after_tx;
                }

                update update_func_fallback {
                    accept [name];
                    change func(record_change_fn);
                    after_action record_after_action;
                    after_transaction record_after_tx;
                    require_atomic false;
                }

                update update_custom_strict {
                    accept [name];
                    change custom(&NON_ATOMIC_CHANGE);
                }

                update update_custom_fallback {
                    accept [name];
                    change custom(&NON_ATOMIC_CHANGE);
                    require_atomic false;
                }

                update update_val_func_strict {
                    accept [name];
                    validate func(record_val_fn);
                }

                update update_before_hook_strict {
                    accept [name];
                    before_action record_before_hook;
                    after_transaction record_after_tx;
                }

                update update_before_hook_fallback {
                    accept [name];
                    before_action record_before_hook;
                    require_atomic false;
                }

                update update_locked_func_strict {
                    accept [name];
                    change optimistic_lock(version);
                    change func(record_change_fn);
                }

                update update_fallback_plain {
                    accept [name];
                    require_atomic false;
                }

                destroy hard_destroy_plain { primary; }

                destroy hard_destroy_func {
                    change func(record_change_fn);
                }
            }
        }
    }
}

mod archival_note {
    use super::*;

    #[archival]
    resource! {
        ArchivalNote {
            table "req_atomic_archival_notes";

            attributes {
                id: Uuid [pk];
                title: String;
            }

            archive {
                exclude_read_actions [archived];
                exclude_destroy_actions [purge];
                unarchive_action unarchive;
            }

            actions {
                create create { primary; accept [title]; }
                read read { primary; }
                read archived { prepare filter(!archived_at.is_nil()); }

                destroy destroy { primary; }

                destroy archive_strict {
                    change func(record_change_fn);
                    after_action record_after_action;
                    after_transaction record_after_tx;
                }

                destroy archive_fallback {
                    change func(record_change_fn);
                    after_action record_after_action;
                    after_transaction record_after_tx;
                    require_atomic false;
                }

                destroy purge {}
            }
        }
    }
}

use archival_note::ArchivalNote;
use widget::Widget;

fn assert_must_be_atomic<T: std::fmt::Debug>(res: Result<T>, action: &str) {
    assert!(
        matches!(res, Err(Error::MustBeAtomic { action: actual, .. }) if actual == action),
        "expected Error::MustBeAtomic for `{action}`, got {res:?}"
    );
}

fn name_input(name: &str) -> FieldMap {
    FieldMap::from([("name".to_string(), Value::from(name))])
}

/// Runs the strict `require_atomic` suite on any atomic-capable backend
/// (Memory, SQLite, or Postgres).
async fn atomic_backend_scenario<D: TransactionSupport + 'static>(data: D) {
    let notified = Arc::new(AtomicUsize::new(0));
    let heard = Arc::clone(&notified);
    let notifier = Arc::new(SyncFnNotifier::new("req_atomic", move |_| {
        heard.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));
    let ctx = Runtime::new(data).bootstrap().with_notifier(notifier);

    let w = Widget::create(&ctx).name("initial").await.unwrap();
    let base_notifs = notified.load(Ordering::SeqCst);

    // 1. Required-atomic updates with non-atomic changes/validations/hooks error with no
    //    writes, callbacks, hooks, or notifications (by-record and by-ID).
    let before_counts = Counters::snapshot();
    for (label, res) in [
        (
            "by_record func",
            w.update_func_strict_on(&ctx).name("changed").await,
        ),
        (
            "update_existing func",
            update_existing(&ctx, "update_func_strict", w.clone(), name_input("changed")).await,
        ),
        (
            "update_existing_dynamic func",
            update_existing_dynamic(
                &ctx,
                &Widget::DEF,
                Widget::DEF.action("update_func_strict").unwrap(),
                w.to_fields(),
                name_input("changed"),
            )
            .await
            .map(|v| v.into_record().unwrap()),
        ),
        (
            "by_id builder func",
            Widget::update_func_strict(&ctx, w.id).name("changed").await,
        ),
        (
            "by_id dynamic func",
            update_dynamic(
                &ctx,
                &Widget::DEF,
                Widget::DEF.action("update_func_strict").unwrap(),
                w.id,
                name_input("changed"),
            )
            .await
            .map(|v| v.into_record().unwrap()),
        ),
        (
            "by_id locked+func",
            update_dynamic(
                &ctx,
                &Widget::DEF,
                Widget::DEF.action("update_locked_func_strict").unwrap(),
                w.id,
                name_input("changed"),
            )
            .await
            .map(|v| v.into_record().unwrap()),
        ),
        (
            "by_record custom",
            w.update_custom_strict_on(&ctx).name("changed").await,
        ),
        (
            "by_record val_func",
            w.update_val_func_strict_on(&ctx).name("changed").await,
        ),
        (
            "by_record before_hook",
            w.update_before_hook_strict_on(&ctx).name("changed").await,
        ),
    ] {
        assert!(
            matches!(res, Err(Error::MustBeAtomic { .. })),
            "{label}: expected MustBeAtomic, got {res:?}"
        );
    }
    before_counts.assert_unchanged("rejected strict updates");

    // Call-site before_action on a require_atomic action fails before any hook/write/notification.
    let call_site_before = Arc::new(AtomicUsize::new(0));
    let call_site_after = Arc::new(AtomicUsize::new(0));
    let call_site_tx = Arc::new(AtomicUsize::new(0));
    let b_ref = Arc::clone(&call_site_before);
    let a_ref = Arc::clone(&call_site_after);
    let t_ref = Arc::clone(&call_site_tx);
    let call_site_res = w
        .update_atomic_on(&ctx)
        .name("changed")
        .before_action(move |_| {
            b_ref.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .after_action(move |_| {
            a_ref.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .after_transaction(move |_| {
            t_ref.fetch_add(1, Ordering::SeqCst);
        })
        .await;
    assert_must_be_atomic(call_site_res, "update_atomic");
    assert_eq!(call_site_before.load(Ordering::SeqCst), 0);
    assert_eq!(call_site_after.load(Ordering::SeqCst), 0);
    assert_eq!(call_site_tx.load(Ordering::SeqCst), 0);

    // No write or notification occurred from any of the rejected updates.
    assert_eq!(notified.load(Ordering::SeqCst), base_notifs);
    assert_eq!(Widget::get(&ctx, w.id).await.unwrap().name, "initial");

    // 2. Same actions with `require_atomic false` fall back and succeed.
    let before = Counters::snapshot();
    let updated = w.update_func_fallback_on(&ctx).name("hello").await.unwrap();
    assert_eq!(updated.name, "HELLO");
    assert_eq!(CHANGE_FN_CALLS.load(Ordering::SeqCst), before.change_fn + 1);
    assert_eq!(
        AFTER_ACTION_CALLS.load(Ordering::SeqCst),
        before.after_action + 1
    );
    assert_eq!(AFTER_TX_CALLS.load(Ordering::SeqCst), before.after_tx + 1);

    let updated = updated
        .update_custom_fallback_on(&ctx)
        .name("world")
        .await
        .unwrap();
    assert_eq!(updated.name, "custom:world");
    let updated = updated
        .update_before_hook_fallback_on(&ctx)
        .name("hooked")
        .await
        .unwrap();
    assert_eq!(updated.name, "hooked");

    // 3. Bulk update follows the same rule (including with stop_on_error=false / Transaction::Off).
    let w2 = Widget::create(&ctx).name("second").await.unwrap();
    let snap = Counters::snapshot();
    let notifs_before_bulk = notified.load(Ordering::SeqCst);
    for opts in [
        BulkUpdateOptions::default(),
        BulkUpdateOptions::new()
            .stop_on_error(false)
            .transaction(BulkTransaction::Off),
    ] {
        let rows = vec![
            (updated.clone(), name_input("bulk_a")),
            (w2.clone(), name_input("bulk_b")),
        ];
        let res = Widget::bulk_update_with_opts(&ctx, "update_func_strict", rows, opts).await;
        assert_must_be_atomic(res, "update_func_strict");
    }
    snap.assert_unchanged("bulk_update strict");
    assert_eq!(notified.load(Ordering::SeqCst), notifs_before_bulk);
    assert_eq!(Widget::get(&ctx, w2.id).await.unwrap().name, "second");

    // Bulk update with `require_atomic false` falls back and succeeds.
    let rows = vec![
        (updated.clone(), name_input("bulk_a")),
        (w2.clone(), name_input("bulk_b")),
    ];
    let bulk_ok = Widget::bulk_update(&ctx, "update_func_fallback", rows)
        .await
        .unwrap();
    assert_eq!(bulk_ok.count, 2);
    assert_eq!(Widget::get(&ctx, w2.id).await.unwrap().name, "BULK_B");

    // Atomic bulk update succeeds and increments `count` atomically.
    let w2_fresh = Widget::get(&ctx, w2.id).await.unwrap();
    let bulk_atomic = Widget::bulk_update(
        &ctx,
        "update_atomic",
        vec![(w2_fresh, name_input("atomic_bulk"))],
    )
    .await
    .unwrap();
    assert_eq!(bulk_atomic.count, 1);
    let w2_after = Widget::get(&ctx, w2.id).await.unwrap();
    assert_eq!(w2_after.name, "atomic_bulk");
    assert_eq!(w2_after.count, 1);

    // 4. Hard destroy is NOT governed by `require_atomic` (matches Ash).
    let h1 = Widget::create(&ctx).name("hard1").await.unwrap();
    let h2 = Widget::create(&ctx).name("hard2").await.unwrap();
    let h3 = Widget::create(&ctx).name("hard3").await.unwrap();
    h1.hard_destroy_func_on(&ctx).await.unwrap();
    assert!(matches!(
        Widget::get(&ctx, h1.id).await,
        Err(Error::NotFound)
    ));
    destroy_dynamic_by_id(
        &ctx,
        &Widget::DEF,
        Widget::DEF.action("hard_destroy_func").unwrap(),
        h2.id,
    )
    .await
    .unwrap();
    assert!(matches!(
        Widget::get(&ctx, h2.id).await,
        Err(Error::NotFound)
    ));
    let hard_bulk = Widget::bulk_destroy_with_opts(
        &ctx,
        "hard_destroy_func",
        &[h3.id],
        BulkDestroyOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(hard_bulk.count, 1);

    // 5. Archival soft destroy follows the rule (by-record, by-ID, and bulk).
    let n1 = ArchivalNote::create(&ctx).title("keep me").await.unwrap();
    let n2 = ArchivalNote::create(&ctx)
        .title("keep me too")
        .await
        .unwrap();
    let snap = Counters::snapshot();
    let notifs_before_archive = notified.load(Ordering::SeqCst);

    assert_must_be_atomic(n1.archive_strict_on(&ctx).await, "archive_strict");
    assert_must_be_atomic(
        ArchivalNote::archive_strict(&ctx, n1.id).await,
        "archive_strict",
    );
    assert_must_be_atomic(
        destroy_dynamic_by_id(
            &ctx,
            &ArchivalNote::DEF,
            ArchivalNote::DEF.action("archive_strict").unwrap(),
            n1.id,
        )
        .await,
        "archive_strict",
    );
    for opts in [
        BulkDestroyOptions::default(),
        BulkDestroyOptions::new()
            .stop_on_error(false)
            .transaction(BulkTransaction::Off),
    ] {
        let res =
            ArchivalNote::bulk_destroy_with_opts(&ctx, "archive_strict", &[n1.id, n2.id], opts)
                .await;
        assert_must_be_atomic(res, "archive_strict");
    }
    snap.assert_unchanged("archival soft destroy strict");
    assert_eq!(notified.load(Ordering::SeqCst), notifs_before_archive);
    assert!(!ArchivalNote::get(&ctx, n1.id).await.unwrap().is_archived());
    assert!(!ArchivalNote::get(&ctx, n2.id).await.unwrap().is_archived());

    // Atomic archival soft destroy (`destroy`, no non-atomic changes) succeeds.
    n1.destroy_on(&ctx).await.unwrap();
    assert!(matches!(
        ArchivalNote::get(&ctx, n1.id).await,
        Err(Error::NotFound)
    ));
    let archived_n1 = ArchivalNote::query(&ctx)
        .action("archived")
        .filter(Filter::eq("id", n1.id))
        .one()
        .await
        .unwrap();
    assert!(archived_n1.is_archived());

    // Archival soft destroy with `require_atomic false` falls back and archives (by-record & bulk).
    n2.archive_fallback_on(&ctx).await.unwrap();
    assert!(matches!(
        ArchivalNote::get(&ctx, n2.id).await,
        Err(Error::NotFound)
    ));
    let archived_n2 = ArchivalNote::query(&ctx)
        .action("archived")
        .filter(Filter::eq("id", n2.id))
        .one()
        .await
        .unwrap();
    assert!(archived_n2.is_archived());
    assert_eq!(archived_n2.title, "KEEP ME TOO");

    let n3 = ArchivalNote::create(&ctx).title("bulk soft").await.unwrap();
    let bulk_soft = ArchivalNote::bulk_destroy_with_opts(
        &ctx,
        "archive_fallback",
        &[n3.id],
        BulkDestroyOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(bulk_soft.count, 1);
    let archived_n3 = ArchivalNote::query(&ctx)
        .action("archived")
        .filter(Filter::eq("id", n3.id))
        .one()
        .await
        .unwrap();
    assert!(archived_n3.is_archived());
    assert_eq!(archived_n3.title, "BULK SOFT");
}

#[tokio::test]
async fn require_atomic_in_memory() {
    let _guard = TEST_LOCK.lock().await;
    atomic_backend_scenario(Memory::new()).await;
}

#[tokio::test]
async fn require_atomic_in_sqlite() {
    let _guard = TEST_LOCK.lock().await;
    let sqlite = Sqlite::memory().await.unwrap();
    sqlite
        .install(&[&Widget::DEF, &ArchivalNote::DEF])
        .await
        .unwrap();
    atomic_backend_scenario(sqlite).await;
}

#[tokio::test]
async fn require_atomic_in_postgres() {
    let _guard = TEST_LOCK.lock().await;
    let url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgres://localhost/ash_test".into());
    let Ok(pg) = Postgres::connect(&url).await else {
        assert!(std::env::var("CI").is_err(), "CI runs Postgres");
        eprintln!("PostgreSQL not reachable; skipping test");
        return;
    };
    pg.install(&[&Widget::DEF, &ArchivalNote::DEF])
        .await
        .unwrap();
    atomic_backend_scenario(pg).await;
}

/// Wrapper around `Memory` that uses `DataLayer`'s default `can_update_atomically == false`
/// and `can_destroy_atomically == false`, and counts every write call.
#[derive(Clone, Default)]
struct NonAtomicMemory {
    inner: Memory,
    writes: Arc<AtomicUsize>,
}

impl NonAtomicMemory {
    fn write_count(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

impl DataLayer for NonAtomicMemory {
    async fn create(&self, plan: &ash_core::CreatePlan<'_>) -> Result<FieldMap> {
        self.inner.create(plan).await
    }

    async fn update(&self, plan: &ash_core::UpdatePlan<'_>) -> Result<FieldMap> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.update(plan).await
    }

    async fn destroy(&self, plan: &ash_core::DestroyPlan<'_>) -> Result<()> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.destroy(plan).await
    }

    async fn run_query(&self, plan: &ash_core::QueryPlan<'_>) -> Result<Vec<FieldMap>> {
        self.inner.run_query(plan).await
    }

    async fn bulk_update(
        &self,
        plan: &ash_core::BulkUpdatePlan<'_>,
    ) -> Result<Vec<Result<FieldMap>>> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.bulk_update(plan).await
    }

    async fn bulk_destroy(&self, plan: &ash_core::BulkDestroyPlan<'_>) -> Result<()> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.bulk_destroy(plan).await
    }
}

impl TransactionSupport for NonAtomicMemory {
    async fn transaction<F, Fut, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Self) -> Fut + Send,
        Fut: std::future::Future<Output = Result<T>> + Send,
        T: Send,
    {
        f(self).await
    }
}

#[tokio::test]
async fn non_atomic_data_layer_refuses_required_atomic_writes_before_any_side_effect() {
    let _guard = TEST_LOCK.lock().await;
    let store = NonAtomicMemory::default();
    assert!(!store.can_update_atomically(&Widget::DEF));
    assert!(!store.can_destroy_atomically(&Widget::DEF));

    let notified = Arc::new(AtomicUsize::new(0));
    let heard = Arc::clone(&notified);
    let notifier = Arc::new(SyncFnNotifier::new("non_atomic", move |_| {
        heard.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));
    let ctx = Runtime::new(store.clone())
        .bootstrap()
        .with_notifier(notifier);

    let w = Widget::create(&ctx).name("original").await.unwrap();
    let note = ArchivalNote::create(&ctx).title("note").await.unwrap();
    let writes_before = store.write_count();
    let notifs_before = notified.load(Ordering::SeqCst);
    let snap = Counters::snapshot();

    // Every required-atomic update path must fail with MustBeAtomic and zero writes/hooks/notifications.
    let tx_hook_calls = Arc::new(AtomicUsize::new(0));
    let tx_hook_ref = Arc::clone(&tx_hook_calls);
    let by_record = w
        .update_atomic_on(&ctx)
        .name("changed")
        .after_transaction(move |_| {
            tx_hook_ref.fetch_add(1, Ordering::SeqCst);
        })
        .await;
    assert_must_be_atomic(by_record, "update_atomic");
    assert_eq!(tx_hook_calls.load(Ordering::SeqCst), 0);

    assert_must_be_atomic(
        Widget::update_atomic(&ctx, w.id).name("changed").await,
        "update_atomic",
    );
    assert_must_be_atomic(
        ash_core::update(&ctx, "update_atomic", w.id, name_input("changed")).await
            as Result<Widget>,
        "update_atomic",
    );
    assert_must_be_atomic(
        update_dynamic(
            &ctx,
            &Widget::DEF,
            Widget::DEF.action("update_atomic").unwrap(),
            w.id,
            name_input("changed"),
        )
        .await,
        "update_atomic",
    );
    assert_must_be_atomic(
        Widget::bulk_update_with_opts(
            &ctx,
            "update_atomic",
            vec![(w.clone(), name_input("changed"))],
            BulkUpdateOptions::new()
                .stop_on_error(false)
                .transaction(BulkTransaction::Off),
        )
        .await,
        "update_atomic",
    );

    // Every required-atomic archival soft destroy path must fail with MustBeAtomic and zero side effects.
    assert_must_be_atomic(note.destroy_on(&ctx).await, "destroy");
    assert_must_be_atomic(ArchivalNote::destroy(&ctx, note.id).await, "destroy");
    assert_must_be_atomic(
        destroy_dynamic_by_id(
            &ctx,
            &ArchivalNote::DEF,
            ArchivalNote::DEF.action("destroy").unwrap(),
            note.id,
        )
        .await,
        "destroy",
    );
    assert_must_be_atomic(
        ArchivalNote::bulk_destroy_with_opts(
            &ctx,
            "destroy",
            &[note.id],
            BulkDestroyOptions::new()
                .stop_on_error(false)
                .transaction(BulkTransaction::Off),
        )
        .await,
        "destroy",
    );

    assert_eq!(store.write_count(), writes_before, "zero writes allowed");
    assert_eq!(
        notified.load(Ordering::SeqCst),
        notifs_before,
        "zero notifications allowed"
    );
    snap.assert_unchanged("non-atomic data layer");
    assert_eq!(Widget::get(&ctx, w.id).await.unwrap().name, "original");
    assert!(
        !ArchivalNote::get(&ctx, note.id)
            .await
            .unwrap()
            .is_archived()
    );

    // `require_atomic false` falls back and succeeds on the non-atomic data layer.
    let fallback_w = w
        .update_fallback_plain_on(&ctx)
        .name("fallback_ok")
        .await
        .unwrap();
    assert_eq!(fallback_w.name, "fallback_ok");

    let bulk_fallback = Widget::bulk_update(
        &ctx,
        "update_fallback_plain",
        vec![(fallback_w, name_input("bulk_fallback_ok"))],
    )
    .await
    .unwrap();
    assert_eq!(bulk_fallback.count, 1);
    assert_eq!(
        Widget::get(&ctx, w.id).await.unwrap().name,
        "bulk_fallback_ok"
    );

    // Soft archival destroy with `require_atomic false` falls back and archives.
    note.archive_fallback_on(&ctx).await.unwrap();
    let archived = ArchivalNote::query(&ctx)
        .action("archived")
        .filter(Filter::eq("id", note.id))
        .one()
        .await
        .unwrap();
    assert!(archived.is_archived());

    // `unarchive` has `require_atomic` true by default, so it is refused on a non-atomic layer.
    let writes_before_unarchive = store.write_count();
    let unarchive_res = ash_archival::unarchive::<ArchivalNote, _>(&ctx, note.id).await;
    assert_must_be_atomic(unarchive_res, "unarchive");
    assert_eq!(store.write_count(), writes_before_unarchive);

    // Hard destroys still succeed on a non-atomic data layer (matching Ash).
    let w_hard = Widget::create(&ctx).name("delete_me").await.unwrap();
    w_hard.hard_destroy_plain_on(&ctx).await.unwrap();
    assert!(matches!(
        Widget::get(&ctx, w_hard.id).await,
        Err(Error::NotFound)
    ));
    let n_purge = ArchivalNote::create(&ctx).title("purge_me").await.unwrap();
    destroy_dynamic_by_id(
        &ctx,
        &ArchivalNote::DEF,
        ArchivalNote::DEF.action("purge").unwrap(),
        n_purge.id,
    )
    .await
    .unwrap();
    assert!(matches!(
        ArchivalNote::get(&ctx, n_purge.id).await,
        Err(Error::NotFound)
    ));
}
