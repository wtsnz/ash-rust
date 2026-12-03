//! `require_atomic` enforcement across Memory, SQLite, Postgres, and a non-atomic data
//! layer wrapper:
//! - On atomic-capable data layers (Memory, SQLite, Postgres), updates and soft destroys
//!   with `require_atomic` (true by default) fail with `Error::MustBeAtomic` before any
//!   read, write, hook, callback, or notification whenever the action cannot run atomically.
//! - On data layers without atomic update support (`can_update_atomically() == false`),
//!   updates and soft destroys fall back to read-then-write and succeed, matching Elixir Ash.
//! - Actions with `require_atomic false` keep the read-then-write fallback.
//! - Hard destroys are not governed by `require_atomic`, matching Ash.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ash_archival::archival;
use ash_core::{
    Actor, Atomic, AtomicContext, AtomicExpr, BulkDestroyOptions, BulkTransaction,
    BulkUpdateOptions, ChangeContext, CustomChange, DataLayer, Error, FieldMap, Filter,
    NoDataLayer, Resource, Result, Runtime, StoreRegistry, StoreTag, SyncFnNotifier,
    TransactionSupport, ValidationContext, Value, destroy_dynamic_by_id, resource, update_dynamic,
    update_existing, update_existing_dynamic,
};
use ash_memory::Memory;
use ash_postgres::Postgres;
use ash_sqlite::Sqlite;
use uuid::Uuid;

static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CHANGE_FN_CALLS: AtomicUsize = AtomicUsize::new(0);
static CUSTOM_CHANGE_CALLS: AtomicUsize = AtomicUsize::new(0);
static ATOMIC_CUSTOM_CALLS: AtomicUsize = AtomicUsize::new(0);
static SET_FN_CALLS: AtomicUsize = AtomicUsize::new(0);
static VAL_FN_CALLS: AtomicUsize = AtomicUsize::new(0);
static BEFORE_HOOK_CALLS: AtomicUsize = AtomicUsize::new(0);
static AFTER_ACTION_CALLS: AtomicUsize = AtomicUsize::new(0);
static AFTER_TX_CALLS: AtomicUsize = AtomicUsize::new(0);

struct Counters {
    change_fn: usize,
    custom_change: usize,
    atomic_custom: usize,
    set_fn: usize,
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
            atomic_custom: ATOMIC_CUSTOM_CALLS.load(Ordering::SeqCst),
            set_fn: SET_FN_CALLS.load(Ordering::SeqCst),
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
        assert_eq!(
            now.atomic_custom, self.atomic_custom,
            "{label}: Atomic CustomChange ran"
        );
        assert_eq!(now.set_fn, self.set_fn, "{label}: SetAttributeFn ran");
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

fn record_set_fn() -> String {
    SET_FN_CALLS.fetch_add(1, Ordering::SeqCst);
    "from_set_fn".to_string()
}

struct AtomicCustomChange;

impl CustomChange for AtomicCustomChange {
    fn apply(&self, ctx: &mut ChangeContext<'_>) -> Result<()> {
        ATOMIC_CUSTOM_CALLS.fetch_add(1, Ordering::SeqCst);
        ctx.fields
            .insert("name".into(), Value::from("atomic_custom"));
        Ok(())
    }

    fn atomic(&self, _ctx: &AtomicContext<'_>) -> Atomic {
        ATOMIC_CUSTOM_CALLS.fetch_add(1, Ordering::SeqCst);
        Atomic::Atomic {
            set: vec![("name".into(), AtomicExpr::value("atomic_custom"))],
            conditions: Vec::new(),
        }
    }
}

static ATOMIC_CUSTOM: AtomicCustomChange = AtomicCustomChange;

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

                update update_locked {
                    accept [name];
                    change optimistic_lock(version);
                }

                update update_locked_func_strict {
                    accept [name];
                    change optimistic_lock(version);
                    change func(record_change_fn);
                }

                update update_set_fn_then_func {
                    change set(name = record_set_fn());
                    change func(record_change_fn);
                }

                update update_atomic_custom_then_val_func {
                    accept [name];
                    change custom(&ATOMIC_CUSTOM);
                    validate func(record_val_fn);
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

mod nullable_lock {
    use super::*;

    resource! {
        NullableLockWidget {
            table "req_atomic_nullable_lock_widgets";

            attributes {
                id: Uuid [pk];
                name: String;
                version: Option<i64>;
            }

            actions {
                create create { primary; accept [name]; }
                read read { primary; }
                update bump {
                    accept [name];
                    change optimistic_lock(version);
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

                update rename {
                    accept [title];
                }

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

mod archival_owned {
    use super::*;

    #[archival]
    resource! {
        ArchivalOwnedNote {
            table "req_atomic_archival_owned_notes";

            attributes {
                id: Uuid [pk];
                owner_id: Uuid;
                title: String;
            }

            archive {
                exclude_read_actions [archived];
                exclude_destroy_actions [];
            }

            actions {
                create create { primary; accept [owner_id, title]; }
                read read { primary; }
                read archived { prepare filter(!archived_at.is_nil()); }
                update edit { accept [title]; }
                destroy destroy { primary; }
            }

            policies {
                policy action_type(create) | action_type(read) | action_type(destroy) {
                    authorize_if always;
                }
                policy action(edit) {
                    authorize_if relates_to(owner_id);
                }
            }
        }
    }
}

mod archival_non_atomic_unarchive {
    use super::*;

    #[archival]
    resource! {
        NonAtomicUnarchiveNote {
            table "req_atomic_non_atomic_unarchive";

            attributes {
                id: Uuid [pk];
                title: String;
            }

            archive {
                exclude_read_actions [archived];
                exclude_destroy_actions [];
                unarchive_action unarchive;
            }

            actions {
                create create { primary; accept [title]; }
                read read { primary; }
                read archived { prepare filter(!archived_at.is_nil()); }
                update unarchive {
                    change func(record_change_fn);
                }
                destroy destroy { primary; }
            }
        }
    }
}

mod orphan_store {
    use super::*;

    pub struct UnregisteredDb;
    impl StoreTag for UnregisteredDb {}

    resource! {
        OrphanWidget {
            store UnregisteredDb;
            table "req_atomic_orphan_widgets";

            attributes {
                id: Uuid [pk];
                name: String;
            }

            actions {
                create create { primary; accept [name]; }
                read read { primary; }
                update rename { accept [name]; }
                update rename_func {
                    accept [name];
                    change func(record_change_fn);
                }
            }
        }
    }
}

use archival_non_atomic_unarchive::NonAtomicUnarchiveNote;
use archival_note::ArchivalNote;
use archival_owned::ArchivalOwnedNote;
use nullable_lock::NullableLockWidget;
use orphan_store::OrphanWidget;
use widget::Widget;

fn title_input(title: &str) -> FieldMap {
    FieldMap::from([("title".to_string(), Value::from(title))])
}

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
    let runtime = Runtime::new(data);
    let ctx = runtime.bootstrap().with_notifier(notifier);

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
        (
            "by_record set_fn_then_func",
            w.update_set_fn_then_func_on(&ctx).await,
        ),
        (
            "by_record atomic_custom_then_val_func",
            w.update_atomic_custom_then_val_func_on(&ctx)
                .name("changed")
                .await,
        ),
        (
            "by_id missing + before_action",
            Widget::update_atomic(&ctx, Uuid::new_v4())
                .name("changed")
                .before_action(|_| Ok(()))
                .await,
        ),
        (
            "by_id missing + after_action on non-atomic",
            Widget::update_func_strict(&ctx, Uuid::new_v4())
                .name("changed")
                .after_action(|_| Ok(()))
                .await,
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

    // 6. Bulk update with optimistic lock: `[valid, stale]` and `[stale, valid]` must not
    //    poison the Postgres transaction or silently roll back the valid row.
    let lock_a = Widget::create(&ctx).name("a_v1").await.unwrap();
    let lock_b = Widget::create(&ctx).name("b_v1").await.unwrap();
    let lock_a_v2 = lock_a.update_locked_on(&ctx).name("a_v2").await.unwrap();
    assert_eq!(lock_a_v2.version, 2);

    // `[valid, stale]`
    let res_vs = Widget::bulk_update_with_opts(
        &ctx,
        "update_locked",
        vec![
            (lock_b.clone(), name_input("b_v2")),
            (lock_a.clone(), name_input("a_stale_ignored")),
        ],
        BulkUpdateOptions::new().return_records(true),
    )
    .await
    .unwrap();
    assert_eq!(res_vs.count, 1);
    assert_eq!(res_vs.error_count, 0);
    assert_eq!(res_vs.records.len(), 1);
    assert_eq!(res_vs.records[0].id, lock_b.id);
    assert_eq!(res_vs.records[0].name, "b_v2");
    assert_eq!(res_vs.records[0].version, 2);
    // Verify in DB (catches silent Postgres COMMIT->ROLLBACK).
    let db_b = Widget::get(&ctx, lock_b.id).await.unwrap();
    assert_eq!(db_b.name, "b_v2");
    assert_eq!(db_b.version, 2);
    let db_a = Widget::get(&ctx, lock_a.id).await.unwrap();
    assert_eq!(db_a.name, "a_v2");
    assert_eq!(db_a.version, 2);

    // `[stale, valid]`
    let res_sv = Widget::bulk_update_with_opts(
        &ctx,
        "update_locked",
        vec![
            (lock_b.clone(), name_input("b_stale_ignored")),
            (db_a.clone(), name_input("a_v3")),
        ],
        BulkUpdateOptions::new().return_records(true),
    )
    .await
    .unwrap();
    assert_eq!(res_sv.count, 1);
    assert_eq!(res_sv.error_count, 0);
    assert_eq!(res_sv.records.len(), 1);
    assert_eq!(res_sv.records[0].id, lock_a.id);
    assert_eq!(res_sv.records[0].name, "a_v3");
    assert_eq!(res_sv.records[0].version, 3);
    let db_a_after = Widget::get(&ctx, lock_a.id).await.unwrap();
    assert_eq!(db_a_after.name, "a_v3");
    assert_eq!(db_a_after.version, 3);
    let db_b_after = Widget::get(&ctx, lock_b.id).await.unwrap();
    assert_eq!(db_b_after.name, "b_v2");
    assert_eq!(db_b_after.version, 2);

    // 7. Bulk update respects primary read / archival visibility filter: an archived row
    //    is not overwritten and does not abort active rows in the same batch.
    let arch_a = ArchivalNote::create(&ctx)
        .title("archived_orig")
        .await
        .unwrap();
    let arch_b = ArchivalNote::create(&ctx)
        .title("active_orig")
        .await
        .unwrap();
    arch_a.destroy_on(&ctx).await.unwrap();

    let bulk_arch = ArchivalNote::bulk_update_with_opts(
        &ctx,
        "rename",
        vec![
            (arch_a.clone(), title_input("overwritten_bad")),
            (arch_b.clone(), title_input("active_updated")),
        ],
        BulkUpdateOptions::new().return_records(true),
    )
    .await
    .unwrap();
    assert_eq!(bulk_arch.count, 1);
    assert_eq!(bulk_arch.error_count, 0);
    assert_eq!(bulk_arch.records.len(), 1);
    assert_eq!(bulk_arch.records[0].id, arch_b.id);
    assert_eq!(bulk_arch.records[0].title, "active_updated");
    let arch_a_stored = ArchivalNote::query(&ctx)
        .action("archived")
        .filter(Filter::eq("id", arch_a.id))
        .one()
        .await
        .unwrap();
    assert_eq!(arch_a_stored.title, "archived_orig");
    assert_eq!(
        ArchivalNote::get(&ctx, arch_b.id).await.unwrap().title,
        "active_updated"
    );

    // 8. Nullable optimistic lock (`version: Option<i64>`) works atomically across all
    //    backends including Postgres.
    let nl = NullableLockWidget::create(&ctx).name("init").await.unwrap();
    assert_eq!(nl.version, None);
    let nl_stale_none = nl.clone();
    let nl_v1 = nl.bump_on(&ctx).name("v1").await.unwrap();
    assert_eq!(nl_v1.name, "v1");
    assert_eq!(nl_v1.version, Some(1));
    assert!(matches!(
        nl_stale_none.bump_on(&ctx).name("stale").await,
        Err(Error::StaleRecord { .. })
    ));
    let nl_v2 = nl_v1.bump_on(&ctx).name("v2").await.unwrap();
    assert_eq!(nl_v2.name, "v2");
    assert_eq!(nl_v2.version, Some(2));

    // 9. Parity on missing/archived records with guards across Memory, SQLite, and Postgres:
    //    - Concurrently deleted locked record returns StaleRecord (not NotFound).
    let doomed = Widget::create(&ctx).name("doomed").await.unwrap();
    doomed.hard_destroy_plain_on(&ctx).await.unwrap();
    let deleted_err = doomed.update_locked_on(&ctx).name("after_delete").await;
    assert!(
        matches!(deleted_err, Err(Error::StaleRecord { .. })),
        "expected StaleRecord on deleted locked record, got {deleted_err:?}"
    );

    //    - Concurrently archived record with a write policy returns StaleRecord (not Forbidden).
    let owner_id = Uuid::new_v4();
    let owned_ctx = runtime.bind(Some(Actor::new(owner_id)), None);
    let owned = ArchivalOwnedNote::create(&owned_ctx)
        .owner_id(owner_id)
        .title("mine")
        .await
        .unwrap();
    owned.destroy_on(&owned_ctx).await.unwrap();
    let archived_err = owned.edit_on(&owned_ctx).title("too_late").await;
    assert!(
        matches!(archived_err, Err(Error::StaleRecord { .. })),
        "expected StaleRecord on concurrently archived policy-guarded record, got {archived_err:?}"
    );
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
        .install(&[
            &Widget::DEF,
            &NullableLockWidget::DEF,
            &ArchivalNote::DEF,
            &ArchivalOwnedNote::DEF,
        ])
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
    pg.install(&[
        &Widget::DEF,
        &NullableLockWidget::DEF,
        &ArchivalNote::DEF,
        &ArchivalOwnedNote::DEF,
    ])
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
async fn non_atomic_data_layer_falls_back_matching_ash() {
    let _guard = TEST_LOCK.lock().await;
    let store = NonAtomicMemory::default();
    assert!(!store.can_update_atomically(&Widget::DEF));
    assert!(!store.can_destroy_atomically(&Widget::DEF));

    let ctx = Runtime::new(store.clone()).bootstrap();

    // Updates with `require_atomic` (true by default) fall back and succeed on a
    // non-atomic data layer, matching Elixir Ash (`Ash.Actions.Update`).
    let w = Widget::create(&ctx).name("original").await.unwrap();
    let by_record = w.update_atomic_on(&ctx).name("by_record").await.unwrap();
    assert_eq!(by_record.name, "by_record");

    let by_record_func = by_record
        .update_func_strict_on(&ctx)
        .name("lower")
        .await
        .unwrap();
    assert_eq!(by_record_func.name, "LOWER");

    let by_id = Widget::update_atomic(&ctx, w.id)
        .name("by_id")
        .await
        .unwrap();
    assert_eq!(by_id.name, "by_id");

    let by_dyn = update_dynamic(
        &ctx,
        &Widget::DEF,
        Widget::DEF.action("update_func_strict").unwrap(),
        w.id,
        name_input("dyn"),
    )
    .await
    .unwrap();
    assert_eq!(by_dyn.get("name"), Some(&Value::from("DYN")));

    let latest = Widget::get(&ctx, w.id).await.unwrap();
    let bulk_res = Widget::bulk_update(
        &ctx,
        "update_func_strict",
        vec![(latest, name_input("bulk_ok"))],
    )
    .await
    .unwrap();
    assert_eq!(bulk_res.count, 1);
    assert_eq!(Widget::get(&ctx, w.id).await.unwrap().name, "BULK_OK");

    // Archival soft destroys and unarchive also fall back and succeed on a non-atomic layer.
    let note = ArchivalNote::create(&ctx).title("note").await.unwrap();
    note.archive_strict_on(&ctx).await.unwrap();
    assert!(matches!(
        ArchivalNote::get(&ctx, note.id).await,
        Err(Error::NotFound)
    ));
    let archived = ArchivalNote::query(&ctx)
        .action("archived")
        .filter(Filter::eq("id", note.id))
        .one()
        .await
        .unwrap();
    assert!(archived.is_archived());
    assert_eq!(archived.title, "NOTE");

    let restored = ash_archival::unarchive::<ArchivalNote, _>(&ctx, note.id)
        .await
        .unwrap();
    assert!(!restored.is_archived());

    let bulk_archive = ArchivalNote::bulk_destroy_with_opts(
        &ctx,
        "archive_strict",
        &[note.id],
        BulkDestroyOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(bulk_archive.count, 1);
    assert!(store.write_count() > 0);

    // Hard destroys still succeed on a non-atomic data layer.
    let w_hard = Widget::create(&ctx).name("delete_me").await.unwrap();
    w_hard.hard_destroy_plain_on(&ctx).await.unwrap();
    assert!(matches!(
        Widget::get(&ctx, w_hard.id).await,
        Err(Error::NotFound)
    ));
}

/// Atomic-capable `Memory` wrapper that counts both reads (`run_query`) and writes,
/// verifying zero DB reads happen before `MustBeAtomic`.
#[derive(Clone, Default)]
struct CountingAtomicMemory {
    inner: Memory,
    reads: Arc<AtomicUsize>,
    writes: Arc<AtomicUsize>,
}

impl CountingAtomicMemory {
    fn read_count(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn write_count(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

impl DataLayer for CountingAtomicMemory {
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
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.run_query(plan).await
    }

    fn can_update_atomically(&self, resource: &ash_core::ResourceDef) -> bool {
        self.inner.can_update_atomically(resource)
    }

    fn can_raise_atomically(&self, resource: &ash_core::ResourceDef) -> bool {
        self.inner.can_raise_atomically(resource)
    }

    async fn update_atomic(&self, plan: &ash_core::AtomicUpdatePlan<'_>) -> Result<Vec<FieldMap>> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.update_atomic(plan).await
    }

    fn can_destroy_atomically(&self, resource: &ash_core::ResourceDef) -> bool {
        self.inner.can_destroy_atomically(resource)
    }

    async fn destroy_atomic(
        &self,
        plan: &ash_core::AtomicDestroyPlan<'_>,
    ) -> Result<Vec<FieldMap>> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.destroy_atomic(plan).await
    }
}

#[tokio::test]
async fn zero_db_reads_before_must_be_atomic() {
    let _guard = TEST_LOCK.lock().await;
    let store = CountingAtomicMemory::default();
    let ctx = Runtime::new(store.clone()).bootstrap();

    let missing = Uuid::new_v4();
    let reads_before = store.read_count();
    let writes_before = store.write_count();

    // By-ID generated builder with call-site hooks fails before `get()`.
    assert_must_be_atomic(
        Widget::update_atomic(&ctx, missing)
            .name("x")
            .before_action(|_| Ok(()))
            .await,
        "update_atomic",
    );
    assert_must_be_atomic(
        Widget::update_func_strict(&ctx, missing)
            .name("x")
            .after_action(|_| Ok(()))
            .await,
        "update_func_strict",
    );
    assert_must_be_atomic(
        ash_core::update::<Widget, _>(&ctx, "update_func_strict", missing, name_input("x")).await,
        "update_func_strict",
    );
    // `ash_archival::unarchive` with a non-atomic `unarchive` action fails before reading.
    assert_must_be_atomic(
        ash_archival::unarchive::<NonAtomicUnarchiveNote, _>(&ctx, missing).await,
        "unarchive",
    );

    assert_eq!(store.read_count(), reads_before, "zero DB reads allowed");
    assert_eq!(store.write_count(), writes_before, "zero DB writes allowed");
}

#[tokio::test]
async fn no_data_layer_and_unregistered_store_surface_missing_store_error() {
    let _guard = TEST_LOCK.lock().await;

    // `NoDataLayer` reports missing data layer (not MustBeAtomic) for both atomic and
    // non-atomic actions.
    let no_dl_ctx = Runtime::new(NoDataLayer).system().bootstrap();
    let id = Uuid::new_v4();
    for res in [
        Widget::update_atomic(&no_dl_ctx, id).name("x").await,
        Widget::update_func_strict(&no_dl_ctx, id).name("x").await,
    ] {
        let err = res.unwrap_err();
        assert!(
            !matches!(err, Error::MustBeAtomic { .. }),
            "NoDataLayer must not mask missing layer with MustBeAtomic: {err:?}"
        );
        assert!(
            err.to_string().contains("has no data layer here"),
            "unexpected NoDataLayer error: {err}"
        );
    }

    // `StoreRegistry` without `UnregisteredDb` reports missing store (not MustBeAtomic)
    // for both atomic and non-atomic actions.
    let registry = StoreRegistry::new();
    let reg_ctx = Runtime::new(registry).bootstrap();
    for res in [
        OrphanWidget::rename(&reg_ctx, id).name("x").await,
        OrphanWidget::rename_func(&reg_ctx, id).name("x").await,
    ] {
        let err = res.unwrap_err();
        assert!(
            !matches!(err, Error::MustBeAtomic { .. }),
            "StoreRegistry must not mask missing store with MustBeAtomic: {err:?}"
        );
        assert!(
            err.to_string()
                .contains("no data layer registered for store"),
            "unexpected StoreRegistry error: {err}"
        );
    }
}
