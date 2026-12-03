use std::path::PathBuf;

use ash_authentication::{AshToken, Claims, DatabaseTokenStore};
use ash_core::{DataLayer, Resource, Runtime, TransactionSupport};
use uuid::Uuid;

ash_core::resource! {
    LegacyToken {
        table "ash_tokens";
        attributes {
            id: Uuid [pk];
            jti: String;
            subject: Uuid;
            purpose: String;
            expires_at: i64;
            revoked: bool = false;
            extra: Option<String>;
        }
        actions {
            create store { primary; accept [jti, subject, purpose, expires_at]; }
            read read { primary; }
        }
    }
}

mod durable_uuid {
    use uuid::Uuid;

    ash_core::resource! {
        DurableUuidToken {
            table "ash_tokens";
            attributes {
                id: Uuid [pk];
                resource: String;
                tenant_key: String;
                jti: String;
                subject: Uuid;
                purpose: String;
                expires_at: i64;
                revoked: bool = false;
                consumed: bool = false;
                extra: Option<String>;
            }
            actions {
                create store {
                    primary;
                    accept [resource, tenant_key, jti, subject, purpose, expires_at, revoked, consumed, extra];
                }
                read read { primary; }
            }
        }
    }
}

use durable_uuid::DurableUuidToken;

fn migrations() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations")
}

async fn seed_legacy<D: DataLayer>(data: D) {
    let ctx = Runtime::new(data).bootstrap();
    LegacyToken::store(&ctx)
        .jti("old-session")
        .subject(Uuid::new_v4())
        .purpose("refresh")
        .expires_at(4102444800_i64)
        .await
        .unwrap();
    assert_eq!(LegacyToken::query(&ctx).all().await.unwrap().len(), 1);
}

async fn write_new_session<D: TransactionSupport>(data: D) {
    let runtime = Runtime::new(data);
    let ctx = runtime.bootstrap();
    assert!(AshToken::query(&ctx).all().await.unwrap().is_empty());
    let store = DatabaseTokenStore::new(
        ctx,
        "User",
        runtime.credential_writes::<AshToken>(["revoked", "consumed"]),
    );
    let claims = Claims {
        sub: Uuid::new_v4().to_string(),
        sub_type: Some("uuid".into()),
        resource: "User".into(),
        credential_version: 0,
        jti: "new-session".into(),
        purpose: "refresh".into(),
        exp: 4102444800,
        iat: 0,
        role: None,
        tenant: None,
    };
    store.store_token(&claims).await.unwrap();
    assert!(store.get_valid_token(&claims).await.unwrap().is_some());
    store.consume(&claims).await.unwrap();
    assert!(store.consume(&claims).await.is_err());
}

fn session(resource: &str, sub: String, sub_type: &str, jti: &str) -> Claims {
    Claims {
        sub,
        sub_type: Some(sub_type.into()),
        resource: resource.into(),
        credential_version: 0,
        jti: jti.into(),
        purpose: "access".into(),
        exp: 4102444800,
        iat: 0,
        role: None,
        tenant: None,
    }
}

/// Rolling back text subjects deletes every persisted session (UUID, UUID-shaped text,
/// plain text and integer alike), narrows `subject` back to UUID, and can be re-applied.
async fn rollback_text_subjects_clears_all_sessions(
    data: ash_postgres::Postgres,
    schema_url: &str,
) {
    let runtime = Runtime::new(data.clone());
    let ctx = runtime.bootstrap();
    let user_store = DatabaseTokenStore::new(
        ctx.clone(),
        "User",
        runtime.credential_writes::<AshToken>(["revoked", "consumed"]),
    );
    let string_user_store = DatabaseTokenStore::new(
        ctx.clone(),
        "StringUser",
        runtime.credential_writes::<AshToken>(["revoked", "consumed"]),
    );
    let int_user_store = DatabaseTokenStore::new(
        ctx.clone(),
        "IntUser",
        runtime.credential_writes::<AshToken>(["revoked", "consumed"]),
    );

    let uuid = session("User", Uuid::new_v4().to_string(), "uuid", "uuid-session");
    let uuid_shaped_text = session(
        "StringUser",
        Uuid::new_v4().to_string(),
        "string",
        "uuid-shaped-text-session",
    );
    let plain_text = session("StringUser", "alice".into(), "string", "plain-text-session");
    let int = session("IntUser", "42".into(), "int", "int-session");

    user_store.store_token(&uuid).await.unwrap();
    string_user_store
        .store_token(&uuid_shaped_text)
        .await
        .unwrap();
    string_user_store.store_token(&plain_text).await.unwrap();
    int_user_store.store_token(&int).await.unwrap();

    assert!(user_store.get_valid_token(&uuid).await.unwrap().is_some());
    assert!(
        string_user_store
            .get_valid_token(&uuid_shaped_text)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        string_user_store
            .get_valid_token(&plain_text)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        int_user_store
            .get_valid_token(&int)
            .await
            .unwrap()
            .is_some()
    );

    assert_eq!(
        data.rollback(migrations()).await.unwrap().as_deref(),
        Some("20261202000000")
    );

    // Use a fresh pool after `ALTER COLUMN TYPE` so Postgres prepared-statement plans match UUID.
    let uuid_data = ash_postgres::Postgres::connect(schema_url).await.unwrap();
    let uuid_ctx = Runtime::new(uuid_data.clone()).bootstrap();
    assert!(
        DurableUuidToken::query(&uuid_ctx)
            .all()
            .await
            .unwrap()
            .is_empty()
    );
    // `subject` narrowed back to UUID: plain text inserts fail, UUID inserts succeed.
    assert!(
        uuid_data
            .execute_sql(
                "INSERT INTO ash_tokens (id, resource, tenant_key, jti, subject, purpose, expires_at) \
                 VALUES ('00000000-0000-0000-0000-000000000099', 'StringUser', 'null', 'bad-text', 'alice', 'access', 4102444800)"
            )
            .await
            .is_err()
    );

    let reupgrade_subject = Uuid::new_v4();
    DurableUuidToken::store(&uuid_ctx)
        .resource("User")
        .tenant_key("null")
        .jti("surviving-uuid-session")
        .subject(reupgrade_subject)
        .purpose("access")
        .expires_at(4102444800_i64)
        .revoked(false)
        .consumed(false)
        .await
        .unwrap();
    let rolled_back_rows = DurableUuidToken::query(&uuid_ctx).all().await.unwrap();
    assert_eq!(rolled_back_rows.len(), 1);
    assert_eq!(rolled_back_rows[0].subject, reupgrade_subject);

    // Up -> down -> up works, keeps UUID rows written while rolled back, and accepts text again.
    assert_eq!(data.migrate(migrations()).await.unwrap().len(), 1);
    assert!(user_store.get_valid_token(&uuid).await.unwrap().is_none());
    assert!(
        string_user_store
            .get_valid_token(&uuid_shaped_text)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        string_user_store
            .get_valid_token(&plain_text)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        int_user_store
            .get_valid_token(&int)
            .await
            .unwrap()
            .is_none()
    );

    let surviving_uuid = session(
        "User",
        reupgrade_subject.to_string(),
        "uuid",
        "surviving-uuid-session",
    );
    assert!(
        user_store
            .get_valid_token(&surviving_uuid)
            .await
            .unwrap()
            .is_some()
    );

    let after_reupgrade_text = session("StringUser", "bob".into(), "string", "after-reupgrade");
    string_user_store
        .store_token(&after_reupgrade_text)
        .await
        .unwrap();
    assert!(
        string_user_store
            .get_valid_token(&after_reupgrade_text)
            .await
            .unwrap()
            .is_some()
    );

    assert_eq!(
        data.rollback(migrations()).await.unwrap().as_deref(),
        Some("20261202000000")
    );
    let uuid_data_after = ash_postgres::Postgres::connect(schema_url).await.unwrap();
    assert!(
        DurableUuidToken::query(&Runtime::new(uuid_data_after).bootstrap())
            .all()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn sqlite_token_upgrade_and_downgrade_invalidate_previous_sessions() {
    let data = ash_sqlite::Sqlite::memory().await.unwrap();
    data.install(&[&LegacyToken::DEF]).await.unwrap();
    seed_legacy(data.clone()).await;
    assert_eq!(data.migrate(migrations()).await.unwrap().len(), 1);
    write_new_session(data.clone()).await;
    assert!(data.rollback(migrations()).await.unwrap().is_some());
    assert!(
        LegacyToken::query(&Runtime::new(data).bootstrap())
            .all()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn postgres_token_upgrade_and_downgrade_invalidate_previous_sessions() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL is required");
    let admin = ash_postgres::Postgres::connect(&url).await.unwrap();
    let schema = format!("token_upgrade_{}", Uuid::new_v4().simple());
    admin
        .execute_sql(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let separator = if url.contains('?') { '&' } else { '?' };
    let schema_url = format!("{url}{separator}options=-c%20search_path%3D{schema}%2Cpublic");
    let data = ash_postgres::Postgres::connect(&schema_url).await.unwrap();
    data.install(&[&LegacyToken::DEF]).await.unwrap();
    seed_legacy(data.clone()).await;
    assert_eq!(data.migrate(migrations()).await.unwrap().len(), 2);
    write_new_session(data.clone()).await;
    rollback_text_subjects_clears_all_sessions(data.clone(), &schema_url).await;
    assert!(data.rollback(migrations()).await.unwrap().is_some());
    assert!(
        LegacyToken::query(&Runtime::new(data).bootstrap())
            .all()
            .await
            .unwrap()
            .is_empty()
    );
    admin
        .execute_sql(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}
