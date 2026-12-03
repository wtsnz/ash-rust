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

fn session(sub: String, sub_type: &str, jti: &str) -> Claims {
    Claims {
        sub,
        sub_type: Some(sub_type.into()),
        resource: "User".into(),
        credential_version: 0,
        jti: jti.into(),
        purpose: "access".into(),
        exp: 4102444800,
        iat: 0,
        role: None,
        tenant: None,
    }
}

/// Text subjects downgrade to UUIDs and back, keeping UUID subjects' sessions; others'
/// can't be kept.
async fn keep_uuid_subject_sessions(data: ash_postgres::Postgres) {
    let runtime = Runtime::new(data.clone());
    let store = DatabaseTokenStore::new(
        runtime.bootstrap(),
        "User",
        runtime.credential_writes::<AshToken>(["revoked", "consumed"]),
    );
    let uuid = session(Uuid::new_v4().to_string(), "uuid", "uuid-session");
    let int = session("42".into(), "int", "int-session");
    store.store_token(&uuid).await.unwrap();
    store.store_token(&int).await.unwrap();
    assert!(data.rollback(migrations()).await.unwrap().is_some());
    assert_eq!(data.migrate(migrations()).await.unwrap().len(), 1);
    assert!(store.get_valid_token(&uuid).await.unwrap().is_some());
    assert!(store.get_valid_token(&int).await.unwrap().is_none());
    assert!(data.rollback(migrations()).await.unwrap().is_some());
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
    let data = ash_postgres::Postgres::connect(&format!(
        "{url}{separator}options=-c%20search_path%3D{schema}%2Cpublic"
    ))
    .await
    .unwrap();
    data.install(&[&LegacyToken::DEF]).await.unwrap();
    seed_legacy(data.clone()).await;
    assert_eq!(data.migrate(migrations()).await.unwrap().len(), 2);
    write_new_session(data.clone()).await;
    keep_uuid_subject_sessions(data.clone()).await;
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
