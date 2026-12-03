//! Actors identified by a primary key of any type, as Ash's `^actor(:id)` is: an integer
//! key (a `bigserial`) or text. `relates_to_actor` and `relate_actor` compare and write
//! the key as the column's type, in every data layer, and an actor with another type of
//! key relates to nothing rather than failing the query.

use ash_core::{Actor, CiString, Date, Error, Resource, Runtime, TransactionSupport, resource};
use ash_memory::Memory;
use ash_postgres::Postgres;
use ash_sqlite::Sqlite;
use uuid::Uuid;

pub mod member {
    use super::*;

    resource! {
        /// Someone with an integer key whose email only they and admins see.
        Member {
            table "actor_key_members";

            actor {
                role: String;
            }

            attributes {
                id: i64 [pk];
                name: String;
                email: String;
            }

            actions {
                create create { primary; accept [name, email]; }
                read read { primary; }
            }

            policies {
                policy always { authorize_if always; }
            }

            field_policies {
                field email {
                    authorize_if relates_to_actor(id);
                    authorize_if actor_attribute_equals(role, "admin");
                }
            }
        }
    }
}

pub mod note {
    use super::*;

    resource! {
        /// Written by a member: only they edit or remove it, or read it unless it's shared.
        Note {
            table "actor_key_notes";

            attributes {
                id: i64 [pk];
                author_id: i64;
                body: String;
                shared: bool = false;
            }

            actions {
                create create {
                    primary;
                    accept [body, shared];
                    change relate_actor(author_id);
                }
                read read { primary; }
                update edit { primary; accept [body]; }
                update edit_reading_first { accept [body]; require_atomic false; }
                // Anyone may take a note over: the atomic path writes the actor's key.
                update claim { change relate_actor(author_id); }
                destroy remove { primary; }
            }

            policies {
                policy action(claim) { authorize_if actor_present; }
                policy action(create) { authorize_if actor_present; }
                policy action(read) {
                    authorize_if relates_to_actor(author_id);
                    authorize_if eq(shared, true);
                }
                policy action(edit) | action(edit_reading_first) | action(remove) {
                    authorize_if relates_to_actor(author_id);
                }
            }
        }
    }
}

pub mod doc {
    use super::*;

    resource! {
        /// Owned by an actor with a text key.
        Doc {
            table "actor_key_docs";

            attributes {
                id: Uuid [pk];
                owner: String;
                title: String;
            }

            actions {
                create create { primary; accept [title]; change relate_actor(owner); }
                read read { primary; }
            }

            policies {
                policy action_type(create) { authorize_if actor_present; }
                policy action_type(read) { authorize_if relates_to_actor(owner); }
            }
        }
    }
}

pub mod customer {
    use super::*;

    resource! {
        /// An actor resource with an integer key.
        Customer {
            table "actor_key_customers";

            attributes {
                id: i64 [pk];
                name: String;
                email: String;
            }

            actions {
                create create { primary; accept [id, name, email]; }
                read read { primary; }
            }

            policies {
                policy always { authorize_if always; }
            }

            field_policies {
                field email { authorize_if relates_to_actor(id); }
            }
        }
    }
}

pub mod staff {
    use super::*;

    resource! {
        /// Another actor resource whose integer keys can equal a customer's.
        Staff {
            table "actor_key_staff";

            attributes {
                id: i64 [pk];
                name: String;
            }

            actions {
                create create { primary; accept [id, name]; }
                read read { primary; }
            }

            policies {
                policy always { authorize_if always; }
            }
        }
    }
}

pub use customer::Customer;
pub use staff::Staff;

pub mod customer_doc {
    use super::*;

    resource! {
        /// Owned by a customer through a `belongs_to` foreign key. Any actor may read it,
        /// so the write policy is what the staff actor's equal key must fail.
        CustomerDoc {
            table "actor_key_customer_docs";

            attributes {
                id: i64 [pk];
                customer_id: i64;
                body: String;
            }

            relationships {
                belongs_to customer: Customer [fk: customer_id];
            }

            actions {
                create create { primary; accept [body, customer_id]; }
                create create_owned { accept [body]; change relate_actor(customer_id); }
                read read { primary; }
                update edit { primary; accept [body]; }
                update edit_reading_first { accept [body]; require_atomic false; }
            }

            policies {
                policy action_type(create) { authorize_if actor_present; }
                policy action_type(read) { authorize_if actor_present; }
                policy action(edit) | action(edit_reading_first) {
                    authorize_if relates_to_actor(customer_id);
                }
            }
        }
    }
}

pub mod staff_doc {
    use super::*;

    resource! {
        /// Readable only by the staff actor whose key `staff_id` holds.
        StaffDoc {
            table "actor_key_staff_docs";

            attributes {
                id: i64 [pk];
                staff_id: i64;
                body: String;
            }

            relationships {
                belongs_to staff: Staff [fk: staff_id];
            }

            actions {
                create create { primary; accept [body, staff_id]; }
                read read { primary; }
            }

            policies {
                policy action_type(create) { authorize_if actor_present; }
                policy action_type(read) { authorize_if relates_to_actor(staff_id); }
            }
        }
    }
}

pub mod ci_doc {
    use super::*;

    resource! {
        /// An owner field of a case-insensitive type: it never holds an actor's key, so
        /// the policies fail closed.
        CiDoc {
            table "actor_key_ci_docs";

            attributes {
                id: Uuid [pk];
                owner: CiString;
                secret: String;
                notes: String;
            }

            actions {
                create create { primary; accept [owner, secret, notes]; }
                read read { primary; }
            }

            policies {
                policy always { authorize_if actor_present; }
            }

            field_policies {
                field secret { authorize_if relates_to_actor(owner); }
                field notes {
                    forbid_if relates_to_actor(owner);
                    authorize_if always;
                }
            }
        }
    }
}

pub mod dated {
    use super::*;

    resource! {
        /// A date field that looks like a text actor's key, but is no key type.
        Dated {
            table "actor_key_dated";

            attributes {
                id: Uuid [pk];
                on_date: Date;
                title: String;
            }

            actions {
                create create { primary; accept [on_date, title]; }
                create create_for_actor { accept [title]; change relate_actor(on_date); }
                read read { primary; }
            }

            policies {
                policy action_type(create) { authorize_if actor_present; }
                policy action_type(read) { authorize_if relates_to_actor(on_date); }
            }
        }
    }
}

use ci_doc::CiDoc;
use customer_doc::CustomerDoc;
use dated::Dated;
use doc::Doc;
use member::Member;
use note::Note;
use staff_doc::StaffDoc;

fn member_actor(member: &Member) -> Actor {
    Actor::new(member.id).with_role("member")
}

async fn integer_actors<D: TransactionSupport + Clone + 'static>(runtime: &Runtime<D>) {
    let system = runtime.system().bind(None, None);
    let ada = Member::create(&system)
        .name("Ada")
        .email("ada@example.com")
        .await
        .unwrap();
    let bob = Member::create(&system)
        .name("Bob")
        .email("bob@example.com")
        .await
        .unwrap();
    let as_ada = runtime.bind(Some(member_actor(&ada)), None);
    let as_bob = runtime.bind(Some(member_actor(&bob)), None);

    // `relate_actor` writes the actor's integer key.
    let note = Note::create(&as_ada).body("first").await.unwrap();
    assert_eq!(note.author_id, ada.id);
    Note::create(&as_bob).body("bob's").await.unwrap();

    // The read filter compares it as an integer, in the data layer.
    let mine = Note::query(&as_ada).all().await.unwrap();
    assert_eq!(
        mine.iter().map(|n| n.body.as_str()).collect::<Vec<_>>(),
        ["first"]
    );
    assert!(matches!(
        Note::get(&as_bob, note.id).await,
        Err(Error::NotFound)
    ));

    // The write check, on the atomic path and on the one that reads first, of a note
    // Bob may read.
    let shared = Note::create(&as_ada)
        .body("shared")
        .shared(true)
        .await
        .unwrap();
    assert_eq!(Note::get(&as_bob, shared.id).await.unwrap().body, "shared");
    let refused = Note::edit(&as_bob, shared.id).body("bob was here").await;
    assert!(matches!(refused, Err(Error::Forbidden)), "{refused:?}");
    let refused = Note::edit_reading_first(&as_bob, shared.id)
        .body("bob was here")
        .await;
    assert!(matches!(refused, Err(Error::Forbidden)), "{refused:?}");
    let edited = Note::edit(&as_ada, shared.id).body("edited").await.unwrap();
    assert_eq!(edited.body, "edited");
    let edited = Note::edit_reading_first(&as_ada, shared.id)
        .body("again")
        .await
        .unwrap();
    assert_eq!(edited.body, "again");
    Note::remove(&as_ada, shared.id).await.unwrap();

    // `relate_actor` on an atomic update writes the integer key too. (Bob can't read
    // Ada's note to update it by id, so a trusted context acts as him.)
    let trusted_bob = runtime.system().bind(Some(member_actor(&bob)), None);
    let claimed = Note::claim(&trusted_bob, note.id).await.unwrap();
    assert_eq!(claimed.author_id, bob.id);
    assert!(Note::query(&as_ada).all().await.unwrap().is_empty());
    Note::remove(&as_bob, note.id).await.unwrap();

    // A field policy relating the record's own key to the actor: each member sees their
    // own email, an admin sees everyone's.
    let ada_seen_by_ada = Member::get(&as_ada, ada.id).await.unwrap();
    assert_eq!(
        ada_seen_by_ada.email.value().map(String::as_str),
        Some("ada@example.com")
    );
    let bob_seen_by_ada = Member::get(&as_ada, bob.id).await.unwrap();
    assert!(bob_seen_by_ada.email.is_forbidden());
    let as_admin = runtime.bind(Some(Actor::new(-1_i64).with_role("admin")), None);
    let bob_seen_by_admin = Member::get(&as_admin, bob.id).await.unwrap();
    assert_eq!(
        bob_seen_by_admin.email.value().map(String::as_str),
        Some("bob@example.com")
    );

    // An actor with another type of key relates to nothing, and the queries still run.
    let note = Note::create(&as_ada).body("private").await.unwrap();
    let shared = Note::create(&as_ada)
        .body("shared")
        .shared(true)
        .await
        .unwrap();
    for other in [Actor::new(Uuid::new_v4()), Actor::new(ada.id.to_string())] {
        let as_other = runtime.bind(Some(other.with_role("member")), None);
        assert!(matches!(
            Note::get(&as_other, note.id).await,
            Err(Error::NotFound)
        ));
        assert_eq!(
            Note::query(&as_other)
                .all()
                .await
                .unwrap()
                .iter()
                .map(|n| n.id)
                .collect::<Vec<_>>(),
            [shared.id]
        );
        for refused in [
            Note::edit(&as_other, shared.id).body("no").await,
            Note::edit_reading_first(&as_other, shared.id)
                .body("no")
                .await,
        ] {
            assert!(matches!(refused, Err(Error::Forbidden)), "{refused:?}");
        }
        let ada_email = Member::get(&as_other, ada.id).await.unwrap().email;
        assert!(ada_email.is_forbidden());
        // Writing its key to an integer column fails its type check.
        assert!(matches!(
            Note::create(&as_other).body("theirs").await,
            Err(Error::TypeMismatch { .. })
        ));
    }
    for other in [Actor::new(Uuid::new_v4()), Actor::new(ada.id.to_string())] {
        let trusted_other = runtime.system().bind(Some(other), None);
        assert!(matches!(
            Note::claim(&trusted_other, note.id).await,
            Err(Error::TypeMismatch { .. })
        ));
    }
    assert_eq!(Note::get(&as_ada, note.id).await.unwrap().body, "private");
    assert_eq!(Note::get(&as_ada, shared.id).await.unwrap().body, "shared");
    Note::remove(&as_ada, shared.id).await.unwrap();

    // A keyset cursor is bound to the actor's key and its type.
    Note::create(&as_ada).body("second").await.unwrap();
    let page = Note::query(&as_ada)
        .page_keyset(1, None, None)
        .await
        .unwrap();
    let after = page.after.expect("a second page");
    assert!(
        Note::query(&as_ada)
            .page_keyset(1, Some(&after), None)
            .await
            .is_ok()
    );
    for other in [Actor::new(bob.id), Actor::new(ada.id.to_string())] {
        let as_other = runtime.bind(Some(other.with_role("member")), None);
        assert!(
            Note::query(&as_other)
                .page_keyset(1, Some(&after), None)
                .await
                .is_err()
        );
    }

    // And to the actor's principal resource: a cursor issued to Customer 7 is rejected
    // for Staff 7 and for an actor without a principal resource.
    let as_customer_7 = runtime.bind(Some(Actor::new(7_i64).of_resource("Customer")), None);
    let as_staff_7 = runtime.bind(Some(Actor::new(7_i64).of_resource("Staff")), None);
    let as_bare_7 = runtime.bind(Some(Actor::new(7_i64)), None);
    let member_page = Member::query(&as_customer_7)
        .page_keyset(1, None, None)
        .await
        .unwrap();
    let member_after = member_page.after.expect("a second page of members");
    assert!(
        Member::query(&as_customer_7)
            .page_keyset(1, Some(&member_after), None)
            .await
            .is_ok()
    );
    for other in [&as_staff_7, &as_bare_7] {
        assert!(
            Member::query(other)
                .page_keyset(1, Some(&member_after), None)
                .await
                .is_err()
        );
    }
}

async fn text_actors<D: TransactionSupport + Clone + 'static>(runtime: &Runtime<D>) {
    let key = format!("user-{}", Uuid::new_v4().simple());
    let as_owner = runtime.bind(Some(Actor::new(key.as_str())), None);
    let doc = Doc::create(&as_owner).title("mine").await.unwrap();
    assert_eq!(doc.owner, key);
    assert_eq!(
        Doc::query(&as_owner)
            .all()
            .await
            .unwrap()
            .iter()
            .map(|d| d.id)
            .collect::<Vec<_>>(),
        [doc.id]
    );
    let as_other = runtime.bind(Some(Actor::new(format!("{key}-other"))), None);
    assert!(Doc::query(&as_other).all().await.unwrap().is_empty());
    // An actor whose key can never relate to a row settles the policy before any record is
    // looked at, so the read is forbidden, as Ash's static forbidden read is.
    let as_int = runtime.bind(Some(Actor::new(7_i64)), None);
    assert!(matches!(
        Doc::query(&as_int).all().await,
        Err(Error::Forbidden)
    ));
}

/// A key no other test run is likely to use, so rows from earlier runs don't interfere.
fn fresh_key() -> i64 {
    i64::from_be_bytes(Uuid::new_v4().as_bytes()[..8].try_into().unwrap()) & i64::MAX
}

/// Two actor resources can have the same key. Ownership checks on a `belongs_to` foreign
/// key and on a primary key tell them apart, in read filters, record checks, atomic and
/// read-first updates, and `relate_actor`.
async fn two_actor_resources<D: TransactionSupport + Clone + 'static>(runtime: &Runtime<D>) {
    let system = runtime.system().bind(None, None);
    let key = fresh_key();
    let customer = Customer::create(&system)
        .id(key)
        .name("Ada")
        .email("ada@example.test")
        .await
        .unwrap();
    let staff = Staff::create(&system).id(key).name("Grace").await.unwrap();
    assert_eq!(customer.id, staff.id);

    let as_customer = runtime.bind(
        Some(Actor::new(customer.id).of_resource(Customer::DEF.name)),
        None,
    );
    let as_staff = runtime.bind(
        Some(Actor::new(staff.id).of_resource(Staff::DEF.name)),
        None,
    );

    // A field policy on the record's own primary key: the customer sees its email, the
    // staff actor with the same key does not.
    assert_eq!(
        Customer::get(&as_customer, customer.id)
            .await
            .unwrap()
            .email
            .value()
            .map(String::as_str),
        Some("ada@example.test")
    );
    assert!(
        Customer::get(&as_staff, customer.id)
            .await
            .unwrap()
            .email
            .is_forbidden()
    );

    // A read policy on a `belongs_to` foreign key: the staff actor with the same key
    // sees none of the customer's records, by filter or by record.
    let customer_doc = CustomerDoc::create(&system)
        .body("customer's")
        .customer_id(customer.id)
        .await
        .unwrap();
    let staff_doc = StaffDoc::create(&system)
        .body("staff's")
        .staff_id(staff.id)
        .await
        .unwrap();
    assert_eq!(
        StaffDoc::query(&as_staff)
            .all()
            .await
            .unwrap()
            .iter()
            .map(|doc| doc.id)
            .collect::<Vec<_>>(),
        [staff_doc.id]
    );
    // An actor of another principal resource can relate to no row, so its read is forbidden
    // before any record is looked at, as Ash's static forbidden read is.
    assert!(matches!(
        StaffDoc::query(&as_customer).all().await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        StaffDoc::get(&as_customer, staff_doc.id).await,
        Err(Error::Forbidden)
    ));

    // The customer may read its own document, but the staff actor with the same key
    // cannot edit it, atomically or after reading it first.
    assert_eq!(
        CustomerDoc::get(&as_customer, customer_doc.id)
            .await
            .unwrap()
            .body,
        "customer's"
    );
    assert_eq!(
        CustomerDoc::get(&as_staff, customer_doc.id)
            .await
            .unwrap()
            .body,
        "customer's"
    );
    for refused in [
        CustomerDoc::edit(&as_staff, customer_doc.id)
            .body("staff was here")
            .await,
        CustomerDoc::edit_reading_first(&as_staff, customer_doc.id)
            .body("staff was here")
            .await,
    ] {
        assert!(matches!(refused, Err(Error::Forbidden)), "{refused:?}");
    }
    let edited = CustomerDoc::edit(&as_customer, customer_doc.id)
        .body("edited")
        .await
        .unwrap();
    assert_eq!(edited.body, "edited");
    let edited = CustomerDoc::edit_reading_first(&as_customer, customer_doc.id)
        .body("again")
        .await
        .unwrap();
    assert_eq!(edited.body, "again");

    // `change relate_actor` on a `belongs_to` foreign key refuses another resource's
    // actor, though its key fits the column.
    let refused = CustomerDoc::create_owned(&as_staff).body("theirs").await;
    assert!(
        matches!(
            &refused,
            Err(Error::Invalid(message))
                if message.contains("Staff") && message.contains("Customer")
        ),
        "{refused:?}"
    );
    let owned = CustomerDoc::create_owned(&as_customer)
        .body("mine")
        .await
        .unwrap();
    assert_eq!(owned.customer_id, customer.id);
}

/// A case-insensitive or date-like field never holds an actor's key. A positive check
/// matches nothing and a deny check fails closed, in every data layer.
async fn unsupported_key_types<D: TransactionSupport + Clone + 'static>(runtime: &Runtime<D>) {
    let system = runtime.system().bind(None, None);
    let doc = CiDoc::create(&system)
        .owner(CiString::parse("ALICE").unwrap())
        .secret("secret")
        .notes("notes")
        .await
        .unwrap();
    for actor in [Actor::new("Alice"), Actor::new("ALICE")] {
        let as_actor = runtime.bind(Some(actor), None);
        let seen = CiDoc::get(&as_actor, doc.id).await.unwrap();
        assert!(seen.secret.is_forbidden(), "{:?}", seen.secret);
        assert!(seen.notes.is_forbidden(), "{:?}", seen.notes);
    }

    Dated::create(&system)
        .on_date(Date::parse("2026-01-02").unwrap())
        .title("dated")
        .await
        .unwrap();
    let as_text = runtime.bind(Some(Actor::new("2026-01-02")), None);
    // `relates_to_actor` on a date field matches nothing, so the read is forbidden.
    assert!(matches!(
        Dated::query(&as_text).all().await,
        Err(Error::Forbidden)
    ));
    // `relate_actor` refuses to write one.
    let refused = Dated::create_for_actor(&as_text).title("theirs").await;
    assert!(
        matches!(refused, Err(Error::TypeMismatch { .. })),
        "{refused:?}"
    );
}

async fn scenario<D: TransactionSupport + Clone + 'static>(data: D) {
    let runtime = Runtime::new(data);
    integer_actors(&runtime).await;
    text_actors(&runtime).await;
    two_actor_resources(&runtime).await;
    unsupported_key_types(&runtime).await;
}

#[tokio::test]
async fn actor_keys_in_memory() {
    scenario(Memory::new()).await;
}

#[tokio::test]
async fn actor_keys_in_sqlite() {
    let sqlite = Sqlite::memory().await.unwrap();
    sqlite
        .install(&[
            &Member::DEF,
            &Note::DEF,
            &Doc::DEF,
            &Customer::DEF,
            &Staff::DEF,
            &CustomerDoc::DEF,
            &StaffDoc::DEF,
            &CiDoc::DEF,
            &Dated::DEF,
        ])
        .await
        .unwrap();
    scenario(sqlite).await;
}

#[tokio::test]
async fn actor_keys_in_postgres() {
    let url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgres://localhost/ash_test".into());
    let Ok(pg) = Postgres::connect(&url).await else {
        assert!(std::env::var("CI").is_err(), "CI runs Postgres");
        eprintln!("PostgreSQL not reachable; skipping test");
        return;
    };
    pg.install(&[
        &Member::DEF,
        &Note::DEF,
        &Doc::DEF,
        &Customer::DEF,
        &Staff::DEF,
        &CustomerDoc::DEF,
        &StaffDoc::DEF,
        &CiDoc::DEF,
        &Dated::DEF,
    ])
    .await
    .unwrap();
    scenario(pg).await;
}
