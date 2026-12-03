//! Actors identified by a primary key of any type, as Ash's `^actor(:id)` is: an integer
//! key (a `bigserial`) or text. `relates_to_actor` and `relate_actor` compare and write
//! the key as the column's type, in every data layer, and an actor with another type of
//! key relates to nothing rather than failing the query.

use ash_core::{Actor, Error, Resource, Runtime, TransactionSupport, resource};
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

use doc::Doc;
use member::Member;
use note::Note;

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
    let as_int = runtime.bind(Some(Actor::new(7_i64)), None);
    assert!(Doc::query(&as_int).all().await.unwrap().is_empty());
}

async fn scenario<D: TransactionSupport + Clone + 'static>(data: D) {
    let runtime = Runtime::new(data);
    integer_actors(&runtime).await;
    text_actors(&runtime).await;
}

#[tokio::test]
async fn actor_keys_in_memory() {
    scenario(Memory::new()).await;
}

#[tokio::test]
async fn actor_keys_in_sqlite() {
    let sqlite = Sqlite::memory().await.unwrap();
    sqlite
        .install(&[&Member::DEF, &Note::DEF, &Doc::DEF])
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
    pg.install(&[&Member::DEF, &Note::DEF, &Doc::DEF])
        .await
        .unwrap();
    scenario(pg).await;
}
