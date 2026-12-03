//! Users with integer keys sign in with passwords, JWTs and API keys: their tokens carry
//! the key as `sub`, sessions are stored and revoked by it, and the actor they
//! authenticate as is identified by it.

use ash_authentication::{AshToken, AuthError, AuthStrategy, JwtService, authentication};
use ash_core::{ActorId, Context, DataLayer, Date, Resource, Runtime};
use ash_memory::Memory;
use ash_sqlite::Sqlite;
use uuid::Uuid;

const SECRET: &str = "integer-key-session-tests-secret-0123456789";
const PASSWORD: &str = "original-password-123";
const NEW_PASSWORD: &str = "replacement-password-456";
const EMAIL: &str = "member@example.test";
const NEIGHBOUR: &str = "neighbour@example.test";

#[authentication]
ash_core::resource! {
    Member {
        table "integer_key_members";
        attributes {
            id: i64 [pk];
            email: String;
            role: String = "member";
        }
        authentication {
            strategy password { identity_field: email; }
            strategy tokens { token_lifetime_secs: 3600; }
            strategy api_key { api_key_field: api_key_hash; }
        }
        identities { identity unique_email [email]; }
        actions {
            read read { primary; }
            update set_key { accept [api_key_hash]; }
        }
    }
}

/// A subject whose key type cannot identify an actor, though it stores as text.
pub mod dated_user {
    use super::*;

    #[authentication]
    ash_core::resource! {
        DatedUser {
            table "dated_key_users";
            attributes {
                id: Date [pk];
                email: String;
            }
            authentication {
                strategy password { identity_field: email; }
                strategy tokens { token_lifetime_secs: 3600; }
            }
            actions {
                read read { primary; }
            }
        }
    }
}

use dated_user::DatedUser;

struct Fixture<D: DataLayer> {
    runtime: Runtime<D>,
    ctx: Context<D>,
    strategy: AuthStrategy<Member>,
    member: Member,
}

async fn fixture<D: DataLayer + Clone>(data: D) -> Fixture<D> {
    let runtime = Runtime::new(data);
    let ctx = runtime.bind(None, None);
    let strategy = Member::auth_strategy(&runtime).with_jwt_service(JwtService::new(SECRET));
    // A neighbour first, whose sessions outlive the member's revocations.
    Member::register_with_password(&ctx)
        .email(NEIGHBOUR)
        .password(PASSWORD)
        .password_confirmation(PASSWORD)
        .await
        .unwrap();
    let member = Member::register_with_password(&ctx)
        .email(EMAIL)
        .password(PASSWORD)
        .password_confirmation(PASSWORD)
        .await
        .unwrap();
    assert!(member.id > 1, "{member:?}");
    Fixture {
        runtime,
        ctx,
        strategy,
        member,
    }
}

async fn signed_in<D: DataLayer>(f: &Fixture<D>, email: &str, password: &str) -> String {
    let (_, pair) = f
        .strategy
        .sign_in_with_password_and_token_pair(&f.ctx, email, password)
        .await
        .unwrap();
    pair.access_token
}

async fn scenario<D: DataLayer + Clone>(f: Fixture<D>) {
    date_primary_keys_never_become_subjects(&f.runtime);
    let jwt = f.strategy.jwt_service().unwrap();

    // The token's subject is the integer key, and authenticating gives an actor with it.
    let (_, pair) = f
        .strategy
        .sign_in_with_password_and_token_pair(&f.ctx, EMAIL, PASSWORD)
        .await
        .unwrap();
    let claims = jwt.verify_token(&pair.access_token).unwrap();
    assert_eq!(claims.sub, f.member.id.to_string());
    let identity = f
        .strategy
        .authenticate(&f.ctx, &pair.access_token)
        .await
        .unwrap();
    assert_eq!(identity.actor().id, ActorId::Int(f.member.id));
    assert_eq!(identity.actor().resource(), Some("Member"));
    assert_eq!(identity.actor().role(), Some("member"));
    assert!(identity.bind(&f.runtime).actor().is_some());

    // Its refresh token rotates, consumed once.
    let (_, next) = f
        .strategy
        .rotate_refresh_token(&f.ctx, &pair.refresh_token)
        .await
        .unwrap();
    assert!(
        f.strategy
            .rotate_refresh_token(&f.ctx, &pair.refresh_token)
            .await
            .is_err()
    );
    assert!(
        f.strategy
            .authenticate(&f.ctx, &next.access_token)
            .await
            .is_ok()
    );

    // Revoking one token, then every session of the subject.
    f.strategy
        .revoke_token(&f.ctx, &pair.access_token)
        .await
        .unwrap();
    assert!(
        f.strategy
            .authenticate(&f.ctx, &pair.access_token)
            .await
            .is_err()
    );
    let other = signed_in(&f, EMAIL, PASSWORD).await;
    let neighbour = signed_in(&f, NEIGHBOUR, PASSWORD).await;
    f.strategy
        .revoke_own_sessions(&f.ctx, &next.access_token)
        .await
        .unwrap();
    for token in [&next.access_token, &other] {
        assert!(f.strategy.authenticate(&f.ctx, token).await.is_err());
    }
    assert!(f.strategy.authenticate(&f.ctx, &neighbour).await.is_ok());

    // A password change and a reset revoke the subject's sessions by its key.
    let before = signed_in(&f, EMAIL, PASSWORD).await;
    f.strategy
        .change_password(&f.ctx, f.member.id, PASSWORD, NEW_PASSWORD, NEW_PASSWORD)
        .await
        .unwrap();
    assert!(f.strategy.authenticate(&f.ctx, &before).await.is_err());
    let before = signed_in(&f, EMAIL, NEW_PASSWORD).await;
    let (_, reset) = f
        .strategy
        .request_password_reset(&f.ctx, EMAIL)
        .await
        .unwrap();
    f.strategy
        .reset_password_with_token(&f.ctx, &reset, PASSWORD, PASSWORD)
        .await
        .unwrap();
    assert!(f.strategy.authenticate(&f.ctx, &before).await.is_err());
    let current = signed_in(&f, EMAIL, PASSWORD).await;
    assert!(f.strategy.authenticate(&f.ctx, &current).await.is_ok());
    assert!(f.strategy.authenticate(&f.ctx, &neighbour).await.is_ok());

    // A subject of another key type, or a non-canonical spelling of this one, finds no
    // one, though it's signed with the right key and its session is stored.
    for subject in [
        ActorId::String(format!("0{}", f.member.id)),
        ActorId::Uuid(Uuid::new_v4()),
    ] {
        let token = jwt
            .sign_access_token(subject, None, None, "Member", 2)
            .unwrap();
        let claims = jwt.verify_token(&token).unwrap();
        f.strategy
            .token_store(&f.ctx)
            .store_token(&claims)
            .await
            .unwrap();
        assert!(f.strategy.authenticate(&f.ctx, &token).await.is_err());
    }
    assert!(
        f.strategy
            .get_user_by_id(&f.ctx, Uuid::new_v4())
            .await
            .is_err()
    );
    assert!(f.strategy.get_user_by_id(&f.ctx, f.member.id).await.is_ok());

    // An API key authenticates the member; `to_actor` identifies them by the integer key.
    let (key, hash) = f.strategy.api_key_service().generate_api_key();
    f.member
        .set_key_on(&f.runtime.system().bind(None, None))
        .api_key_hash(Some(hash))
        .await
        .unwrap();
    let member = f.strategy.authenticate_api_key(&f.ctx, &key).await.unwrap();
    let actor = f.strategy.to_actor(&member).unwrap();
    assert_eq!(actor.id, ActorId::Int(f.member.id));
    assert_eq!(actor.resource(), Some("Member"));
    assert!(actor.attr("api_key_hash").is_none());
    assert!(actor.attr("hashed_password").is_none());
}

/// A key type no token can carry is refused before anything is signed or stored.
fn date_primary_keys_never_become_subjects<D: DataLayer>(runtime: &Runtime<D>) {
    let strategy = DatedUser::auth_strategy(runtime);
    let user = DatedUser::from_fields(&ash_core::fields! {
        "id" => "2026-01-02",
        "email" => "dated@example.test",
    })
    .unwrap();
    let error = strategy.to_actor(&user).unwrap_err();
    assert!(
        matches!(error, AuthError::Core(ash_core::Error::TypeMismatch { .. })),
        "{error:?}"
    );
    assert!(error.to_string().contains("date"), "{error}");
    // The key stores as text, which is why the declared type must be checked too.
    assert_eq!(user.pk(), ash_core::Value::String("2026-01-02".into()));
}

#[tokio::test]
async fn integer_keys_in_memory() {
    scenario(fixture(Memory::new()).await).await;
}

#[tokio::test]
async fn integer_keys_in_sqlite() {
    let data = Sqlite::memory().await.unwrap();
    data.install(&[
        &<Member as ash_core::Resource>::DEF,
        &<AshToken as ash_core::Resource>::DEF,
    ])
    .await
    .unwrap();
    scenario(fixture(data).await).await;
}

#[tokio::test]
async fn integer_keys_in_postgres() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL is required");
    let admin = ash_postgres::Postgres::connect(&url).await.unwrap();
    let schema = format!("integer_keys_{}", Uuid::new_v4().simple());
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
    data.install(&[
        &<Member as ash_core::Resource>::DEF,
        &<AshToken as ash_core::Resource>::DEF,
    ])
    .await
    .unwrap();
    scenario(fixture(data).await).await;
    admin
        .execute_sql(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}
