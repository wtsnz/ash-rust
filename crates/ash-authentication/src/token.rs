use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ash_core::{ActorId, AttrType};
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{AuthError, Result};

fn default_purpose() -> String {
    "access".to_string()
}

/// JWT token claims payload conforming to RFC 7519 standards.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Claims {
    /// Subject: the authenticated record's primary key as canonical text (as
    /// [`ActorId`] displays it), whatever its key type. Read it with [`Claims::subject`].
    pub sub: String,
    /// Resource namespace. Required; pre-version tokens are rejected.
    pub resource: String,
    /// Subject's persisted credential version when issued.
    pub credential_version: i64,
    /// Expiration time (seconds since Unix epoch).
    pub exp: u64,
    /// Issued-at time (seconds since Unix epoch).
    pub iat: u64,
    /// Unique token identifier (JTI) for revocation tracking.
    pub jti: String,
    /// Purpose of this token ("access", "refresh", "password_reset", etc.).
    #[serde(default = "default_purpose")]
    pub purpose: String,
    /// Optional user role (e.g. "admin", "member").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Optional tenant string identifier for multi-tenant isolation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
}

impl Claims {
    /// The subject's key, read as the subject resource's primary key type `ty`. Only
    /// the canonical text [`JwtService`] signs is accepted.
    pub fn subject(&self, ty: AttrType) -> Result<ActorId> {
        ActorId::parse(ty, &self.sub)
            .ok_or_else(|| AuthError::InvalidToken("invalid subject".into()))
    }
}

/// Token pair returned upon successful authentication or token refresh.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TokenPair {
    /// Short-lived bearer token used for accessing protected resources.
    pub access_token: String,
    /// Long-lived token used for rotating and issuing new token pairs.
    pub refresh_token: String,
    /// Access token validity duration in seconds.
    pub expires_in: u64,
    /// Authorization header scheme (always "Bearer").
    pub token_type: String,
}

/// JWT signing and cryptographic verification only. Use `AuthStrategy::authenticate`
/// for the asynchronous persisted session and subject checks.
#[derive(Clone)]
pub struct JwtService {
    encoding_key: EncodingKey,
    decoding_key: DecodingKey,
    token_lifetime: Duration,
    refresh_token_lifetime: Duration,
    reset_token_lifetime: Duration,
    confirmation_token_lifetime: Duration,
}

impl JwtService {
    /// Create a new `JwtService` with a secret signing key.
    pub fn new(secret: impl AsRef<[u8]>) -> Self {
        let secret_bytes = secret.as_ref();
        Self {
            encoding_key: EncodingKey::from_secret(secret_bytes),
            decoding_key: DecodingKey::from_secret(secret_bytes),
            token_lifetime: Duration::from_secs(3600), // Default 1 hour
            refresh_token_lifetime: Duration::from_secs(86400 * 14), // Default 14 days
            reset_token_lifetime: Duration::from_secs(900), // Default 15 minutes
            confirmation_token_lifetime: Duration::from_secs(86400 * 3), // Default 3 days
        }
    }

    /// Set custom access token lifetime duration.
    pub fn with_lifetime(mut self, lifetime: Duration) -> Self {
        self.token_lifetime = lifetime;
        self
    }

    /// Set custom refresh token lifetime duration.
    pub fn with_refresh_lifetime(mut self, lifetime: Duration) -> Self {
        self.refresh_token_lifetime = lifetime;
        self
    }

    /// Set custom password reset token lifetime duration.
    pub fn with_reset_lifetime(mut self, lifetime: Duration) -> Self {
        self.reset_token_lifetime = lifetime;
        self
    }

    /// Set custom email confirmation token lifetime duration.
    pub fn with_confirmation_lifetime(mut self, lifetime: Duration) -> Self {
        self.confirmation_token_lifetime = lifetime;
        self
    }

    /// Access token lifetime duration.
    pub fn token_lifetime(&self) -> Duration {
        self.token_lifetime
    }

    /// Refresh token lifetime duration.
    pub fn refresh_token_lifetime(&self) -> Duration {
        self.refresh_token_lifetime
    }

    /// Password reset token lifetime duration.
    pub fn reset_token_lifetime(&self) -> Duration {
        self.reset_token_lifetime
    }

    /// Confirmation token lifetime duration.
    pub fn confirmation_token_lifetime(&self) -> Duration {
        self.confirmation_token_lifetime
    }

    /// Generate and sign a new JWT access token (alias for [`sign_access_token`]).
    pub fn sign_token(
        &self,
        subject: impl Into<ActorId>,
        role: Option<String>,
        tenant: Option<String>,
        resource: &str,
        credential_version: i64,
    ) -> Result<String> {
        self.sign_access_token(subject, role, tenant, resource, credential_version)
    }

    /// Generate and sign a short-lived JWT access token (`purpose = "access"`).
    pub fn sign_access_token(
        &self,
        subject: impl Into<ActorId>,
        role: Option<String>,
        tenant: Option<String>,
        resource: &str,
        credential_version: i64,
    ) -> Result<String> {
        self.sign_custom_token(
            subject.into(),
            "access",
            self.token_lifetime,
            role,
            tenant,
            (resource, credential_version),
        )
    }

    /// Generate and sign a long-lived JWT refresh token (`purpose = "refresh"`).
    pub fn sign_refresh_token(
        &self,
        subject: impl Into<ActorId>,
        role: Option<String>,
        tenant: Option<String>,
        resource: &str,
        credential_version: i64,
    ) -> Result<String> {
        self.sign_custom_token(
            subject.into(),
            "refresh",
            self.refresh_token_lifetime,
            role,
            tenant,
            (resource, credential_version),
        )
    }

    /// Generate and sign a short-lived password reset token (`purpose = "password_reset"`).
    pub fn sign_reset_token(
        &self,
        subject: impl Into<ActorId>,
        tenant: Option<String>,
        resource: &str,
        credential_version: i64,
    ) -> Result<String> {
        self.sign_custom_token(
            subject.into(),
            "password_reset",
            self.reset_token_lifetime,
            None,
            tenant,
            (resource, credential_version),
        )
    }

    /// Generate and sign an email confirmation token (`purpose = "email_confirmation"`).
    pub fn sign_confirmation_token(
        &self,
        subject: impl Into<ActorId>,
        tenant: Option<String>,
        resource: &str,
        credential_version: i64,
    ) -> Result<String> {
        self.sign_custom_token(
            subject.into(),
            "email_confirmation",
            self.confirmation_token_lifetime,
            None,
            tenant,
            (resource, credential_version),
        )
    }

    /// Generate an `(access_token, refresh_token)` pair for the given user.
    pub fn sign_token_pair(
        &self,
        subject: impl Into<ActorId>,
        role: Option<String>,
        tenant: Option<String>,
        resource: &str,
        credential_version: i64,
    ) -> Result<TokenPair> {
        let subject = subject.into();
        let access_token = self.sign_access_token(
            subject.clone(),
            role.clone(),
            tenant.clone(),
            resource,
            credential_version,
        )?;
        let refresh_token =
            self.sign_refresh_token(subject, role, tenant, resource, credential_version)?;

        Ok(TokenPair {
            access_token,
            refresh_token,
            expires_in: self.token_lifetime.as_secs(),
            token_type: "Bearer".to_string(),
        })
    }

    fn sign_custom_token(
        &self,
        subject: ActorId,
        purpose: &str,
        lifetime: Duration,
        role: Option<String>,
        tenant: Option<String>,
        namespace: (&str, i64),
    ) -> Result<String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| AuthError::Crypto(e.to_string()))?
            .as_secs();

        let exp = now + lifetime.as_secs();
        let jti = Uuid::new_v4().to_string();

        let claims = Claims {
            sub: subject.to_string(),
            resource: namespace.0.into(),
            credential_version: namespace.1,
            exp,
            iat: now,
            jti,
            purpose: purpose.to_string(),
            role,
            tenant,
        };

        encode(&Header::default(), &claims, &self.encoding_key)
            .map_err(|e| AuthError::InvalidToken(e.to_string()))
    }

    /// Verify signature and expiry only. This does not authenticate a request, check
    /// revocation, resolve tenancy, or load the live subject.
    pub fn verify_token(&self, token: &str) -> Result<Claims> {
        let validation = Validation {
            leeway: 0,
            ..Validation::default()
        };

        let token_data = decode::<Claims>(token, &self.decoding_key, &validation).map_err(|e| {
            if e.kind() == &jsonwebtoken::errors::ErrorKind::ExpiredSignature {
                AuthError::TokenExpired
            } else {
                AuthError::InvalidToken(e.to_string())
            }
        })?;

        let claims = token_data.claims;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| AuthError::Crypto(error.to_string()))?
            .as_secs();
        if claims.exp <= now {
            return Err(AuthError::TokenExpired);
        }

        Ok(claims)
    }

    /// Verify a token and ensure its purpose matches the expected purpose (e.g. "access", "refresh", "password_reset").
    pub fn verify_token_with_purpose(&self, token: &str, expected_purpose: &str) -> Result<Claims> {
        let claims = self.verify_token(token)?;
        if claims.purpose != expected_purpose {
            return Err(AuthError::InvalidToken(format!(
                "invalid token purpose: expected '{}', got '{}'",
                expected_purpose, claims.purpose
            )));
        }
        Ok(claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_expiring_now_are_rejected() {
        let service =
            JwtService::new("expiry-boundary-secret-key-0123456789").with_lifetime(Duration::ZERO);
        let token = service
            .sign_access_token(Uuid::new_v4(), None, None, "User", 0)
            .unwrap();
        assert!(matches!(
            service.verify_token(&token),
            Err(AuthError::TokenExpired)
        ));
    }

    #[test]
    fn test_jwt_sign_and_verify() {
        let service = JwtService::new("my-super-secret-key-that-is-at-least-32-chars-long");
        let user_id = Uuid::new_v4();

        let token = service
            .sign_token(user_id, Some("admin".to_string()), None, "User", 0)
            .unwrap();

        let claims = service.verify_token(&token).unwrap();
        assert_eq!(claims.subject(AttrType::Uuid).unwrap(), user_id.into());
        assert_eq!(claims.role.as_deref(), Some("admin"));
        assert_eq!(claims.purpose, "access");
        assert!(claims.tenant.is_none());
    }

    #[test]
    fn subjects_of_any_key_type() {
        let service = JwtService::new("my-super-secret-key-that-is-at-least-32-chars-long");
        let token = service
            .sign_access_token(42_i64, None, None, "User", 0)
            .unwrap();
        let claims = service.verify_token(&token).unwrap();
        assert_eq!(claims.sub, "42");
        assert_eq!(claims.subject(AttrType::Integer).unwrap(), ActorId::Int(42));
        assert!(claims.subject(AttrType::Uuid).is_err());
        let token = service
            .sign_access_token("alice", None, None, "User", 0)
            .unwrap();
        let claims = service.verify_token(&token).unwrap();
        assert_eq!(
            claims.subject(AttrType::String).unwrap(),
            ActorId::String("alice".into())
        );
        assert!(claims.subject(AttrType::Integer).is_err());
    }

    #[test]
    fn test_jwt_token_pair_and_purpose() {
        let service = JwtService::new("my-super-secret-key-that-is-at-least-32-chars-long");
        let user_id = Uuid::new_v4();

        let pair = service
            .sign_token_pair(user_id, Some("member".to_string()), None, "User", 0)
            .unwrap();

        assert_eq!(pair.token_type, "Bearer");
        assert_eq!(pair.expires_in, 3600);

        let access_claims = service
            .verify_token_with_purpose(&pair.access_token, "access")
            .unwrap();
        assert_eq!(access_claims.sub, user_id.to_string());

        let refresh_claims = service
            .verify_token_with_purpose(&pair.refresh_token, "refresh")
            .unwrap();
        assert_eq!(refresh_claims.sub, user_id.to_string());

        // Attempting to verify refresh token as access token must fail
        assert!(
            service
                .verify_token_with_purpose(&pair.refresh_token, "access")
                .is_err()
        );
    }
}
