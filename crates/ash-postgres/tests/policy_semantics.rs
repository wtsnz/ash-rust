//! End-to-end verification of Ash policy evaluation semantics across Memory, SQLite and
//! Postgres: clauses evaluate in declaration order with the first deciding clause winning,
//! default is deny, bypass position matters, unsupported checks fail closed, and field
//! policies follow the same rules. Every case checks reads (SQL/memory filter), atomic
//! updates (`write_filter`) and non-atomic updates (`authorize_write`) for agreement.

use ash_core::{Actor, CiString, Error, Filter, Resource, Runtime, TransactionSupport, resource};
use ash_memory::Memory;
use ash_postgres::Postgres;
use ash_sqlite::Sqlite;
use uuid::Uuid;

fn noop_hook(_fields: &mut ash_core::FieldMap) -> ash_core::Result<()> {
    Ok(())
}

pub mod forbid_only_doc {
    use super::*;

    resource! {
        ForbidOnlyDoc {
            table "polsem_forbid_only_docs";

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                blocked: Option<bool>;
                title: String;
            }

            actions {
                create create { primary; accept [batch_id, blocked, title]; }
                read read { primary; }
                update update { primary; accept [title]; }
                update update_record {
                    accept [title];
                    before_action noop_hook;
                    require_atomic false;
                }
            }

            policies {
                policy always {
                    forbid_if eq(blocked, true);
                }
            }
        }
    }
}

pub mod ordered_doc {
    use super::*;

    resource! {
        OrderedDoc {
            table "polsem_ordered_docs";

            actor {
                role: String;
            }

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                flag_a: Option<bool>;
                flag_b: Option<bool>;
                flag_c: Option<bool>;
                title: String;
            }

            actions {
                create create { primary; accept [batch_id, flag_a, flag_b, flag_c, title]; }
                // `authorize_if a; forbid_if b`: when both true, authorized.
                read read_auth_then_forbid { primary; }
                // `forbid_if b; authorize_if a`: when both true, forbidden.
                read read_forbid_then_auth {}
                // `authorize_unless a; forbid_if b; authorize_if c`
                read read_auth_unless {}
                // `forbid_unless a; authorize_if b`
                read read_forbid_unless {}
                update update_auth_then_forbid { accept [title]; }
                update update_auth_then_forbid_record {
                    accept [title];
                    before_action noop_hook;
                    require_atomic false;
                }
                update update_forbid_then_auth { accept [title]; }
                update update_forbid_then_auth_record {
                    accept [title];
                    before_action noop_hook;
                    require_atomic false;
                }
                update update_auth_unless { accept [title]; }
                update update_forbid_unless { accept [title]; }
            }

            policies {
                policy action(create) {
                    authorize_if always;
                }
                policy action(read_auth_then_forbid)
                    | action(update_auth_then_forbid)
                    | action(update_auth_then_forbid_record)
                {
                    authorize_if eq(flag_a, true);
                    forbid_if eq(flag_b, true);
                }
                policy action(read_forbid_then_auth)
                    | action(update_forbid_then_auth)
                    | action(update_forbid_then_auth_record)
                {
                    forbid_if eq(flag_b, true);
                    authorize_if eq(flag_a, true);
                }
                policy action(read_auth_unless) | action(update_auth_unless) {
                    authorize_unless eq(flag_a, true);
                    forbid_if eq(flag_b, true);
                    authorize_if eq(flag_c, true);
                }
                policy action(read_forbid_unless) | action(update_forbid_unless) {
                    forbid_unless eq(flag_a, true);
                    authorize_if eq(flag_b, true);
                }
            }
        }
    }
}

pub mod unsupported_doc {
    use super::*;

    resource! {
        /// Exercises an `Unsupported` check (`relates_to_actor` on a `CiString` attribute)
        /// in every clause kind.
        UnsupportedDoc {
            table "polsem_unsupported_docs";

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                ci_owner: CiString;
                open: bool;
                title: String;
            }

            actions {
                create create { primary; accept [batch_id, ci_owner, open, title]; }
                read read_auth_if { primary; }
                read read_auth_unless {}
                read read_forbid_if {}
                read read_auth_before_forbid_if {}
                read read_forbid_unless {}
                read read_auth_before_forbid_unless {}
                update update_auth_if { accept [title]; before_action noop_hook; require_atomic false; }
                update update_auth_unless { accept [title]; before_action noop_hook; require_atomic false; }
                update update_forbid_if { accept [title]; before_action noop_hook; require_atomic false; }
                update update_auth_before_forbid_if { accept [title]; before_action noop_hook; require_atomic false; }
                update update_forbid_unless { accept [title]; before_action noop_hook; require_atomic false; }
                update update_auth_before_forbid_unless { accept [title]; before_action noop_hook; require_atomic false; }
            }

            policies {
                policy action(create) { authorize_if always; }
                policy action(read_auth_if) | action(update_auth_if) {
                    authorize_if relates_to_actor(ci_owner);
                    authorize_if eq(open, true);
                }
                policy action(read_auth_unless) | action(update_auth_unless) {
                    authorize_unless relates_to_actor(ci_owner);
                    authorize_if eq(open, true);
                }
                policy action(read_forbid_if) | action(update_forbid_if) {
                    forbid_if relates_to_actor(ci_owner);
                    authorize_if always;
                }
                policy action(read_auth_before_forbid_if) | action(update_auth_before_forbid_if) {
                    authorize_if eq(open, true);
                    forbid_if relates_to_actor(ci_owner);
                }
                policy action(read_forbid_unless) | action(update_forbid_unless) {
                    forbid_unless relates_to_actor(ci_owner);
                    authorize_if always;
                }
                policy action(read_auth_before_forbid_unless) | action(update_auth_before_forbid_unless) {
                    authorize_if eq(open, true);
                    forbid_unless relates_to_actor(ci_owner);
                }
            }
        }
    }
}

pub mod bypass_pos_doc {
    use super::*;

    resource! {
        /// A bypass placed after a normal policy: the policy before the bypass must still
        /// pass, while a passing bypass skips only policies after it.
        BypassPosDoc {
            table "polsem_bypass_pos_docs";

            actor {
                active: bool;
                role: String;
            }

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                owner_id: Uuid;
                flag_a: bool;
                flag_b: bool;
                flag_c: bool;
                title: String;
            }

            actions {
                create create { primary; accept [batch_id, owner_id, flag_a, flag_b, flag_c, title]; }
                read read { primary; }
                read read_record_bypass {}
                update update { primary; accept [title]; }
                update update_record {
                    accept [title];
                    before_action noop_hook;
                    require_atomic false;
                }
                update update_record_bypass {
                    accept [title];
                    before_action noop_hook;
                    require_atomic false;
                }
            }

            policies {
                policy action(create) {
                    authorize_if always;
                }

                // Actor-level bypass in the middle: active must hold before admin bypass applies.
                policy action(read) | action(update) | action(update_record) {
                    authorize_if actor_attribute_equals(active, true);
                }
                bypass action(read) | action(update) | action(update_record) {
                    authorize_if actor_attribute_equals(role, "admin");
                }
                policy action(read) | action(update) | action(update_record) {
                    authorize_if relates_to_actor(owner_id);
                }

                // Record-level bypass in the middle: flag_a && (flag_b || flag_c).
                policy action(read_record_bypass) | action(update_record_bypass) {
                    authorize_if eq(flag_a, true);
                }
                bypass action(read_record_bypass) | action(update_record_bypass) {
                    authorize_if eq(flag_b, true);
                }
                policy action(read_record_bypass) | action(update_record_bypass) {
                    authorize_if eq(flag_c, true);
                }
            }
        }
    }
}

pub mod field_policy_doc {
    use super::*;

    resource! {
        FieldPolicyDoc {
            table "polsem_field_policy_docs";

            actor {
                role: String;
            }

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                locked: bool;
                forbid_only_secret: Option<String>;
                ordered_note: Option<String>;
            }

            actions {
                create create { primary; accept [batch_id, locked, forbid_only_secret, ordered_note]; }
                read read { primary; }
            }

            policies {
                policy always { authorize_if always; }
            }

            field_policies {
                // Forbid-only field policy: no clause authorizes, so always hidden.
                field forbid_only_secret {
                    forbid_if eq(locked, true);
                }
                // Clause order in field policy: auditor sees even when locked; others see only unlocked.
                field ordered_note {
                    authorize_if actor_attribute_equals(role, "auditor");
                    forbid_if eq(locked, true);
                    authorize_if always;
                }
            }
        }
    }
}

use bypass_pos_doc::BypassPosDoc;
use field_policy_doc::FieldPolicyDoc;
use forbid_only_doc::ForbidOnlyDoc;
use ordered_doc::OrderedDoc;
use unsupported_doc::UnsupportedDoc;

async fn test_forbid_only<D: TransactionSupport + Clone + 'static>(runtime: &Runtime<D>) {
    let system = runtime.system().bind(None, None);
    let user = runtime.bind(Some(Actor::new(Uuid::new_v4())), None);
    let batch = Uuid::new_v4();

    let unlocked = ForbidOnlyDoc::create(&system)
        .batch_id(batch)
        .blocked(false)
        .title("open")
        .await
        .unwrap();
    let _blocked = ForbidOnlyDoc::create(&system)
        .batch_id(batch)
        .blocked(true)
        .title("blocked")
        .await
        .unwrap();
    let _null_doc = ForbidOnlyDoc::create(&system)
        .batch_id(batch)
        .blocked(None)
        .title("null")
        .await
        .unwrap();

    // A forbid-only policy can let no one read, whatever the rows hold (blocked=false or
    // NULL too), so the read is forbidden, as Ash's static forbidden read is.
    let rows = ForbidOnlyDoc::query(&user)
        .filter(ForbidOnlyDoc::batch_id.eq(batch))
        .all()
        .await;
    assert!(
        matches!(rows, Err(Error::Forbidden)),
        "forbid-only policy must deny all reads"
    );

    // Atomic and non-atomic writes are denied too.
    let atomic = ForbidOnlyDoc::update(&user, unlocked.id).title("x").await;
    assert!(
        matches!(atomic, Err(Error::Forbidden | Error::NotFound)),
        "{atomic:?}"
    );
    let record_write = unlocked.update_record_on(&user).title("x").await;
    assert!(
        matches!(record_write, Err(Error::Forbidden)),
        "{record_write:?}"
    );

    // System actor still bypasses.
    let sys_rows = ForbidOnlyDoc::query(&system)
        .filter(ForbidOnlyDoc::batch_id.eq(batch))
        .all()
        .await
        .unwrap();
    assert_eq!(sys_rows.len(), 3);
}

async fn test_clause_order_and_unless<D: TransactionSupport + Clone + 'static>(
    runtime: &Runtime<D>,
) {
    let system = runtime.system().bind(None, None);
    let user = runtime.bind(Some(Actor::new(Uuid::new_v4())), None);
    let batch = Uuid::new_v4();

    // Seed records covering true/false/null combinations.
    let cases = [
        (Some(true), Some(true), Some(false), "t_t_f"),
        (Some(true), Some(false), Some(false), "t_f_f"),
        (Some(true), None, Some(false), "t_n_f"),
        (Some(false), Some(true), Some(true), "f_t_t"),
        (Some(false), Some(false), Some(true), "f_f_t"),
        (Some(false), Some(false), Some(false), "f_f_f"),
        (None, Some(true), Some(false), "n_t_f"),
        (Some(true), Some(true), Some(true), "t_t_t"),
        (Some(true), Some(false), Some(true), "t_f_t"),
    ];

    let mut records = Vec::new();
    for (a, b, c, label) in cases {
        let rec = OrderedDoc::create(&system)
            .batch_id(batch)
            .flag_a(a)
            .flag_b(b)
            .flag_c(c)
            .title(label)
            .await
            .unwrap();
        records.push((rec, a == Some(true), b == Some(true), c == Some(true)));
    }

    // 1. `authorize_if a; forbid_if b`: allows iff a == true (even when b == true).
    let read1: Vec<Uuid> = OrderedDoc::query(&user)
        .filter(OrderedDoc::batch_id.eq(batch))
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    for (rec, a, _b, _c) in &records {
        assert_eq!(
            read1.contains(&rec.id),
            *a,
            "read_auth_then_forbid mismatch on {}",
            rec.title
        );
        let write_rec = rec
            .update_auth_then_forbid_record_on(&user)
            .title("ok")
            .await;
        assert_eq!(
            write_rec.is_ok(),
            *a,
            "update_auth_then_forbid_record mismatch on {}",
            rec.title
        );
        let write_atomic = OrderedDoc::update_auth_then_forbid(&user, rec.id)
            .title("ok2")
            .await;
        assert_eq!(
            write_atomic.is_ok(),
            *a,
            "update_auth_then_forbid mismatch on {}",
            rec.title
        );
    }

    // 2. `forbid_if b; authorize_if a`: allows iff !b && a (including when b is NULL!).
    let read2: Vec<Uuid> = OrderedDoc::read_forbid_then_auth(&user)
        .filter(OrderedDoc::batch_id.eq(batch))
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    for (rec, a, b, _c) in &records {
        let expected = !*b && *a;
        assert_eq!(
            read2.contains(&rec.id),
            expected,
            "read_forbid_then_auth mismatch on {}",
            rec.title
        );
        let write_rec = rec
            .update_forbid_then_auth_record_on(&user)
            .title("ok")
            .await;
        assert_eq!(
            write_rec.is_ok(),
            expected,
            "update_forbid_then_auth_record mismatch on {}",
            rec.title
        );
        let write_atomic = OrderedDoc::update_forbid_then_auth(&user, rec.id)
            .title("ok2")
            .await;
        // Note: atomic update by id also requires the primary read (`read_auth_then_forbid`),
        // which is `a`. Since `expected = !b && a` implies `a`, both agree.
        assert_eq!(
            write_atomic.is_ok(),
            expected,
            "update_forbid_then_auth mismatch on {}",
            rec.title
        );
    }

    // 3. `authorize_unless a; forbid_if b; authorize_if c`: allows iff !a || (!b && c).
    let read3: Vec<Uuid> = OrderedDoc::read_auth_unless(&user)
        .filter(OrderedDoc::batch_id.eq(batch))
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    for (rec, a, b, c) in &records {
        let expected = !*a || (!*b && *c);
        assert_eq!(
            read3.contains(&rec.id),
            expected,
            "read_auth_unless mismatch on {}",
            rec.title
        );
        let write_rec = rec.update_auth_unless_on(&user).title("u").await;
        assert_eq!(
            write_rec.is_ok(),
            expected,
            "update_auth_unless mismatch on {}",
            rec.title
        );
    }

    // 4. `forbid_unless a; authorize_if b`: allows iff a && b.
    let read4: Vec<Uuid> = OrderedDoc::read_forbid_unless(&user)
        .filter(OrderedDoc::batch_id.eq(batch))
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    for (rec, a, b, _c) in &records {
        let expected = *a && *b;
        assert_eq!(
            read4.contains(&rec.id),
            expected,
            "read_forbid_unless mismatch on {}",
            rec.title
        );
        let write_rec = rec.update_forbid_unless_on(&user).title("v").await;
        assert_eq!(
            write_rec.is_ok(),
            expected,
            "update_forbid_unless mismatch on {}",
            rec.title
        );
    }
}

async fn test_unsupported_clauses<D: TransactionSupport + Clone + 'static>(runtime: &Runtime<D>) {
    let system = runtime.system().bind(None, None);
    let alice = runtime.bind(Some(Actor::new("alice")), None);
    let batch = Uuid::new_v4();

    let open_doc = UnsupportedDoc::create(&system)
        .batch_id(batch)
        .ci_owner(CiString::parse("ALICE").unwrap())
        .open(true)
        .title("open")
        .await
        .unwrap();
    let closed_doc = UnsupportedDoc::create(&system)
        .batch_id(batch)
        .ci_owner(CiString::parse("ALICE").unwrap())
        .open(false)
        .title("closed")
        .await
        .unwrap();

    // AuthorizeIf(Unsupported) does not decide -> falls through to `authorize_if eq(open, true)`.
    let r = UnsupportedDoc::query(&alice)
        .filter(UnsupportedDoc::batch_id.eq(batch))
        .all()
        .await
        .unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].id, open_doc.id);
    assert!(open_doc.update_auth_if_on(&alice).title("ok").await.is_ok());
    assert!(matches!(
        closed_doc.update_auth_if_on(&alice).title("no").await,
        Err(Error::Forbidden)
    ));

    // AuthorizeUnless(Unsupported) does not decide -> falls through to `authorize_if eq(open, true)`.
    let r = UnsupportedDoc::read_auth_unless(&alice)
        .filter(UnsupportedDoc::batch_id.eq(batch))
        .all()
        .await
        .unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].id, open_doc.id);
    assert!(
        open_doc
            .update_auth_unless_on(&alice)
            .title("ok")
            .await
            .is_ok()
    );
    assert!(matches!(
        closed_doc.update_auth_unless_on(&alice).title("no").await,
        Err(Error::Forbidden)
    ));

    // ForbidIf(Unsupported) decides forbidden even with `authorize_if always` after it; it
    // decides before any record is looked at, so the read is forbidden.
    let r = UnsupportedDoc::read_forbid_if(&alice)
        .filter(UnsupportedDoc::batch_id.eq(batch))
        .all()
        .await;
    assert!(matches!(r, Err(Error::Forbidden)));
    assert!(matches!(
        open_doc.update_forbid_if_on(&alice).title("no").await,
        Err(Error::Forbidden)
    ));

    // AuthorizeIf(open) before ForbidIf(Unsupported): open=true decides authorized before forbid runs.
    let r = UnsupportedDoc::read_auth_before_forbid_if(&alice)
        .filter(UnsupportedDoc::batch_id.eq(batch))
        .all()
        .await
        .unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].id, open_doc.id);
    assert!(
        open_doc
            .update_auth_before_forbid_if_on(&alice)
            .title("ok")
            .await
            .is_ok()
    );
    assert!(matches!(
        closed_doc
            .update_auth_before_forbid_if_on(&alice)
            .title("no")
            .await,
        Err(Error::Forbidden)
    ));

    // ForbidUnless(Unsupported) decides forbidden even with `authorize_if always` after it;
    // it decides before any record is looked at, so the read is forbidden.
    let r = UnsupportedDoc::read_forbid_unless(&alice)
        .filter(UnsupportedDoc::batch_id.eq(batch))
        .all()
        .await;
    assert!(matches!(r, Err(Error::Forbidden)));
    assert!(matches!(
        open_doc.update_forbid_unless_on(&alice).title("no").await,
        Err(Error::Forbidden)
    ));

    // AuthorizeIf(open) before ForbidUnless(Unsupported): open=true decides authorized first.
    let r = UnsupportedDoc::read_auth_before_forbid_unless(&alice)
        .filter(UnsupportedDoc::batch_id.eq(batch))
        .all()
        .await
        .unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].id, open_doc.id);
    assert!(
        open_doc
            .update_auth_before_forbid_unless_on(&alice)
            .title("ok")
            .await
            .is_ok()
    );
    assert!(matches!(
        closed_doc
            .update_auth_before_forbid_unless_on(&alice)
            .title("no")
            .await,
        Err(Error::Forbidden)
    ));
}

async fn test_bypass_position<D: TransactionSupport + Clone + 'static>(runtime: &Runtime<D>) {
    let system = runtime.system().bind(None, None);
    let batch = Uuid::new_v4();
    let owner_id = Uuid::new_v4();
    let other_id = Uuid::new_v4();

    let doc = BypassPosDoc::create(&system)
        .batch_id(batch)
        .owner_id(owner_id)
        .flag_a(true)
        .flag_b(false)
        .flag_c(false)
        .title("owned")
        .await
        .unwrap();

    // Inactive admin (even if owner!): policy before bypass fails -> DENIED!
    let inactive_admin = runtime.bind(
        Some(
            Actor::new(owner_id)
                .with_attr("active", false)
                .with_attr("role", "admin"),
        ),
        None,
    );
    // The failing policy depends only on the actor, so the read is forbidden outright.
    assert!(
        matches!(
            BypassPosDoc::query(&inactive_admin)
                .filter(BypassPosDoc::batch_id.eq(batch))
                .all()
                .await,
            Err(Error::Forbidden)
        ),
        "bypass must not rescue a failing policy declared before it"
    );
    assert!(matches!(
        BypassPosDoc::update(&inactive_admin, doc.id)
            .title("nope")
            .await,
        Err(Error::Forbidden | Error::NotFound)
    ));
    assert!(matches!(
        doc.update_record_on(&inactive_admin).title("nope").await,
        Err(Error::Forbidden)
    ));

    // Active admin (not owner): first policy passes, bypass skips ownership policy -> ALLOWED!
    let active_admin = runtime.bind(
        Some(
            Actor::new(other_id)
                .with_attr("active", true)
                .with_attr("role", "admin"),
        ),
        None,
    );
    let seen = BypassPosDoc::query(&active_admin)
        .filter(BypassPosDoc::batch_id.eq(batch))
        .all()
        .await
        .unwrap();
    assert_eq!(seen.len(), 1);
    assert!(
        BypassPosDoc::update(&active_admin, doc.id)
            .title("by admin")
            .await
            .is_ok()
    );
    assert!(
        doc.update_record_on(&active_admin)
            .title("by admin 2")
            .await
            .is_ok()
    );

    // Active owner (not admin): first policy passes, bypass skipped, ownership policy passes -> ALLOWED!
    let active_owner = runtime.bind(
        Some(
            Actor::new(owner_id)
                .with_attr("active", true)
                .with_attr("role", "user"),
        ),
        None,
    );
    assert_eq!(
        BypassPosDoc::query(&active_owner)
            .filter(BypassPosDoc::batch_id.eq(batch))
            .all()
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        doc.update_record_on(&active_owner)
            .title("by owner")
            .await
            .is_ok()
    );

    // Active non-owner: first policy passes, bypass skipped, ownership fails -> DENIED!
    let active_other = runtime.bind(
        Some(
            Actor::new(other_id)
                .with_attr("active", true)
                .with_attr("role", "user"),
        ),
        None,
    );
    assert!(
        BypassPosDoc::query(&active_other)
            .filter(BypassPosDoc::batch_id.eq(batch))
            .all()
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        doc.update_record_on(&active_other).title("nope").await,
        Err(Error::Forbidden)
    ));

    // Record-level bypass in the middle: `flag_a && (flag_b || flag_c)`.
    let rec_batch = Uuid::new_v4();
    let mut rec_cases = Vec::new();
    for a in [false, true] {
        for b in [false, true] {
            for c in [false, true] {
                let r = BypassPosDoc::create(&system)
                    .batch_id(rec_batch)
                    .owner_id(owner_id)
                    .flag_a(a)
                    .flag_b(b)
                    .flag_c(c)
                    .title(format!("{a}_{b}_{c}"))
                    .await
                    .unwrap();
                rec_cases.push((r, a && (b || c)));
            }
        }
    }
    let read_ids: Vec<Uuid> = BypassPosDoc::read_record_bypass(&active_other)
        .filter(BypassPosDoc::batch_id.eq(rec_batch))
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    for (r, expected) in &rec_cases {
        assert_eq!(
            read_ids.contains(&r.id),
            *expected,
            "record bypass read mismatch on {}",
            r.title
        );
        let w = r.update_record_bypass_on(&active_other).title("ok").await;
        assert_eq!(
            w.is_ok(),
            *expected,
            "record bypass write mismatch on {}",
            r.title
        );
    }
}

async fn test_field_policies<D: TransactionSupport + Clone + 'static>(runtime: &Runtime<D>) {
    let system = runtime.system().bind(None, None);
    let user = runtime.bind(
        Some(Actor::new(Uuid::new_v4()).with_attr("role", "user")),
        None,
    );
    let auditor = runtime.bind(
        Some(Actor::new(Uuid::new_v4()).with_attr("role", "auditor")),
        None,
    );
    let batch = Uuid::new_v4();

    let unlocked = FieldPolicyDoc::create(&system)
        .batch_id(batch)
        .locked(false)
        .forbid_only_secret("top-secret")
        .ordered_note("open-note")
        .await
        .unwrap();
    let locked = FieldPolicyDoc::create(&system)
        .batch_id(batch)
        .locked(true)
        .forbid_only_secret("top-secret-2")
        .ordered_note("locked-note")
        .await
        .unwrap();

    // Forbid-only field policy hides the field even when locked=false.
    let u_unlocked = FieldPolicyDoc::get(&user, unlocked.id).await.unwrap();
    assert_eq!(u_unlocked.forbid_only_secret, None);
    assert_eq!(u_unlocked.ordered_note.as_deref(), Some("open-note"));

    let u_locked = FieldPolicyDoc::get(&user, locked.id).await.unwrap();
    assert_eq!(u_locked.forbid_only_secret, None);
    assert_eq!(u_locked.ordered_note, None);

    // Auditor hits `authorize_if role == "auditor"` before `forbid_if locked == true`.
    let a_locked = FieldPolicyDoc::get(&auditor, locked.id).await.unwrap();
    assert_eq!(a_locked.forbid_only_secret, None);
    assert_eq!(a_locked.ordered_note.as_deref(), Some("locked-note"));

    // Client filter sees `forbid_only_secret` as null everywhere (SQL/memory filter agrees).
    let client_eq = ash_core::ClientExpr::new(
        Filter::eq("batch_id", batch) & Filter::eq("forbid_only_secret", "top-secret"),
    );
    let found = FieldPolicyDoc::query(&user)
        .filter(client_eq.into_filter())
        .all()
        .await
        .unwrap();
    assert!(
        found.is_empty(),
        "forbid-only field must not be searchable via client filter"
    );

    let client_is_nil = ash_core::ClientExpr::new(
        Filter::eq("batch_id", batch) & Filter::is_nil("forbid_only_secret"),
    );
    let nil_rows = FieldPolicyDoc::query(&user)
        .filter(client_is_nil.into_filter())
        .all()
        .await
        .unwrap();
    assert_eq!(nil_rows.len(), 2);

    // System actor still sees all fields unredacted.
    let sys_locked = FieldPolicyDoc::get(&system, locked.id).await.unwrap();
    assert_eq!(
        sys_locked.forbid_only_secret.as_deref(),
        Some("top-secret-2")
    );
    assert_eq!(sys_locked.ordered_note.as_deref(), Some("locked-note"));
}

async fn scenario<D: TransactionSupport + Clone + 'static>(data: D) {
    let runtime = Runtime::new(data);
    test_forbid_only(&runtime).await;
    test_clause_order_and_unless(&runtime).await;
    test_unsupported_clauses(&runtime).await;
    test_bypass_position(&runtime).await;
    test_field_policies(&runtime).await;
}

const RESOURCES: &[&ash_core::ResourceDef] = &[
    &ForbidOnlyDoc::DEF,
    &OrderedDoc::DEF,
    &UnsupportedDoc::DEF,
    &BypassPosDoc::DEF,
    &FieldPolicyDoc::DEF,
];

#[tokio::test]
async fn policy_semantics_in_memory() {
    scenario(Memory::new()).await;
}

#[tokio::test]
async fn policy_semantics_in_sqlite() {
    let sqlite = Sqlite::memory().await.unwrap();
    sqlite.install(RESOURCES).await.unwrap();
    scenario(sqlite).await;
}

#[tokio::test]
async fn policy_semantics_in_postgres() {
    let url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgres://localhost/ash_test".into());
    let Ok(pg) = Postgres::connect(&url).await else {
        assert!(std::env::var("CI").is_err(), "CI runs Postgres");
        eprintln!("PostgreSQL not reachable; skipping test");
        return;
    };
    pg.install(RESOURCES).await.unwrap();
    scenario(pg).await;
}
