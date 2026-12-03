use ash_core::{Actor, Error, Resource, resource};
use ash_memory::Memory;
use ash_sqlite::Sqlite;
use uuid::Uuid;

resource! {
Document {
    table "documents";

actor {
    role: String;
    status: String;
    clearance: String;
}

attributes {
    id: Uuid [pk];
    title: String;
    author_id: Uuid;
    classified: bool [default: false];
    confidential_notes: Option<String>;
}

actions {
    create create {
        primary;
        accept [title, author_id, classified, confidential_notes];
    }

    read read {
        primary;
    }

    update update {
        primary;
        accept [title, classified, confidential_notes];
    }
}

policies {
    // 1. Bypass block: Admins bypass all subsequent restrictions completely
    bypass {
        authorize_if actor_attribute_equals(role, "admin");
    }

    // 2. Hard forbid: Banned actors can NEVER read or write anything, even if they are the author
    policy {
        forbid_if actor_attribute_equals(status, "banned");
        authorize_if relates_to_actor(author_id);
    }

    // 3. Negative check: Only unclassified documents can be accessed unless actor has security clearance
    policy action_type(read) {
        forbid_unless relates_to_actor(author_id);
        authorize_unless eq(classified, true);
    }
}

field_policies {
    // 4. Field level policy: confidential_notes is hidden if the actor is not security officer
    field confidential_notes {
        forbid_unless actor_attribute_equals(clearance, "top_secret");
        authorize_if always;
    }
}
}}

#[tokio::test]
async fn test_bypass_policy_in_memory() {
    let mem = Memory::new();
    let ctx_runtime = ash_core::Runtime::new(mem);
    let ctx = ctx_runtime.bootstrap();

    let author_id = Uuid::new_v4();
    let other_user_id = Uuid::new_v4();

    let author_actor = Actor::new(author_id)
        .with_attr("status", "active")
        .with_attr("clearance", "top_secret");
    let author_ctx = ctx_runtime.bind(Some(author_actor), ctx.tenant().map(str::to_owned));

    // Create a document by author
    let doc = Document::create(&author_ctx)
        .title("Secret Project")
        .author_id(author_id)
        .classified(false)
        .confidential_notes("Launch on Tuesday")
        .await
        .unwrap();

    // Normal user (not author) cannot read
    let normal_actor = Actor::new(other_user_id).with_attr("role", "user");
    let normal_ctx = ctx_runtime.bind(Some(normal_actor), ctx.tenant().map(str::to_owned));

    let docs = Document::query(&normal_ctx).all().await.unwrap();
    assert_eq!(docs.len(), 0, "Normal user cannot see author's doc");

    // Admin actor bypasses all checks!
    let admin_actor = Actor::new(Uuid::new_v4()).with_attr("role", "admin");
    let admin_ctx = ctx_runtime.bind(Some(admin_actor), ctx.tenant().map(str::to_owned));

    let admin_docs = Document::query(&admin_ctx).all().await.unwrap();
    assert_eq!(
        admin_docs.len(),
        1,
        "Admin bypasses check and sees all documents"
    );
    assert_eq!(admin_docs[0].id, doc.id);

    // Admin can also update, bypassing author ownership check
    let updated = Document::update(&admin_ctx, doc.id)
        .title("Secret Project Revised by Admin")
        .await
        .unwrap();
    assert_eq!(updated.title, "Secret Project Revised by Admin");
}

#[tokio::test]
async fn test_forbid_if_blocks_even_author() {
    let mem = Memory::new();
    let ctx_runtime = ash_core::Runtime::new(mem);
    let ctx = ctx_runtime.bootstrap();

    let author_id = Uuid::new_v4();
    let author_ctx = ctx_runtime.bind(
        Some(Actor::new(author_id).with_attr("status", "active")),
        ctx.tenant().map(str::to_owned),
    );

    let doc = Document::create(&author_ctx)
        .title("My Draft")
        .author_id(author_id)
        .classified(false)
        .await
        .unwrap();

    // Author without ban can read:
    let active_author = Actor::new(author_id).with_attr("status", "active");
    let active_ctx = ctx_runtime.bind(Some(active_author), ctx.tenant().map(str::to_owned));
    let my_docs = Document::query(&active_ctx).all().await.unwrap();
    assert_eq!(my_docs.len(), 1);

    // Banned author is hard-forbidden by `forbid_if`
    let banned_author = Actor::new(author_id).with_attr("status", "banned");
    let banned_ctx = ctx_runtime.bind(Some(banned_author), ctx.tenant().map(str::to_owned));

    // The ban settles against the actor alone, so the read is forbidden outright, as Ash
    // forbids a read its policies decide statically, not answered with no rows.
    let banned_read = Document::query(&banned_ctx).all().await.unwrap_err();
    assert!(matches!(banned_read, Error::Forbidden), "Banned author is forbidden from querying");

    let write_res = Document::update(&banned_ctx, doc.id)
        .title("Hacked Title")
        .await;
    assert!(
        matches!(write_res, Err(Error::NotFound | Error::Forbidden)),
        "Banned user cannot update"
    );
}

#[tokio::test]
async fn test_field_policy_forbid_unless() {
    let mem = Memory::new();
    let ctx_runtime = ash_core::Runtime::new(mem);
    let ctx = ctx_runtime.bootstrap();

    let author_id = Uuid::new_v4();
    let author_create_ctx = ctx_runtime.bind(
        Some(
            Actor::new(author_id)
                .with_attr("status", "active")
                .with_attr("clearance", "top_secret"),
        ),
        ctx.tenant().map(str::to_owned),
    );

    let doc = Document::create(&author_create_ctx)
        .title("Architecture Spec")
        .author_id(author_id)
        .classified(false)
        .confidential_notes("Private Server Keys")
        .await
        .unwrap();

    // Author without top_secret clearance sees confidential_notes as None (redacted)
    let author_ctx = ctx_runtime.bind(
        Some(
            Actor::new(author_id)
                .with_attr("status", "active")
                .with_attr("clearance", "standard"),
        ),
        ctx.tenant().map(str::to_owned),
    );
    let read_doc = Document::get(&author_ctx, doc.id).await.unwrap();
    assert_eq!(
        read_doc.confidential_notes, None,
        "confidential_notes should be redacted"
    );

    // Officer with top_secret clearance sees confidential_notes intact
    let officer_ctx = ctx_runtime.bind(
        Some(
            Actor::new(author_id)
                .with_attr("status", "active")
                .with_attr("clearance", "top_secret"),
        ),
        ctx.tenant().map(str::to_owned),
    );
    let officer_doc = Document::get(&officer_ctx, doc.id).await.unwrap();
    assert_eq!(
        officer_doc.confidential_notes,
        Some("Private Server Keys".into()),
        "Officer with top_secret sees unredacted notes"
    );
}

#[tokio::test]
async fn test_extended_policies_in_sqlite() {
    let sqlite = Sqlite::memory().await.unwrap();
    sqlite.install(&[&Document::DEF]).await.unwrap();
    let ctx_runtime = ash_core::Runtime::new(sqlite);
    let ctx = ctx_runtime.bootstrap();

    let author_id = Uuid::new_v4();
    let author_ctx = ctx_runtime.bind(
        Some(Actor::new(author_id).with_attr("status", "active")),
        ctx.tenant().map(str::to_owned),
    );

    let doc = Document::create(&author_ctx)
        .title("SQLite Spec")
        .author_id(author_id)
        .classified(false)
        .await
        .unwrap();

    // Non-admin query
    let user_ctx = ctx_runtime.bind(
        Some(Actor::new(Uuid::new_v4()).with_attr("role", "user")),
        ctx.tenant().map(str::to_owned),
    );
    let user_docs = Document::query(&user_ctx).all().await.unwrap();
    assert_eq!(user_docs.len(), 0);

    // Admin query bypass in SQL
    let admin_ctx = ctx_runtime.bind(
        Some(Actor::new(Uuid::new_v4()).with_attr("role", "admin")),
        ctx.tenant().map(str::to_owned),
    );
    let admin_docs = Document::query(&admin_ctx).all().await.unwrap();
    assert_eq!(admin_docs.len(), 1);
    assert_eq!(admin_docs[0].id, doc.id);
}
