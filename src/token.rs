//! API-token generation, hashing, and the token-management routes.
//!
//! A token secret is shown once and never stored: only its SHA-256 hash is
//! written to SQLite. Rotation is an ordinary create-then-revoke pair, so a
//! consumer can overlap the two credentials while it updates its environment.
//! The first token is bootstrapped from a local request when no token is
//! active, unless the operator has explicitly declared the API exposed.

use axum::{
    Json,
    body::Bytes,
    extract::{Extension, Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    AppState, RequestPeer, api,
    error::{ApiError, ErrorResponse},
    ident::IdentError,
    store::{ApiTokenRow, InsertApiToken, RevokeApiToken},
};

/// The prefix makes a copied secret recognisable without being a credential by
/// itself. Authentication hashes the complete string, prefix included.
pub(crate) const TOKEN_PREFIX: &str = "atlas_";

const SECRET_BYTES: usize = 32;
const ID_BYTES: usize = 16;
const MAX_NAME_CHARS: usize = 128;
const MAX_EXPIRY_DAYS: u32 = 3650;
/// Bound the live credential set. A caller may still revoke tokens and create
/// replacements; this only stops an authenticated client from filling the
/// table forever in one loop.
const MAX_ACTIVE_TOKENS: i64 = 100;

/// A freshly generated token, before only its hash is sent to the database.
pub(crate) struct TokenSecret {
    pub id: String,
    pub secret: String,
    pub hash: String,
}

impl TokenSecret {
    pub fn generate() -> Result<Self, IdentError> {
        let mut secret_bytes = [0_u8; SECRET_BYTES];
        getrandom::fill(&mut secret_bytes).map_err(|_| IdentError::Entropy)?;
        let id = random_id()?;
        let secret = format!("{TOKEN_PREFIX}{}", hex::encode(secret_bytes));
        let hash = hash(&secret);
        Ok(Self { id, secret, hash })
    }
}

pub(crate) fn random_id() -> Result<String, IdentError> {
    let mut bytes = [0_u8; ID_BYTES];
    getrandom::fill(&mut bytes).map_err(|_| IdentError::Entropy)?;
    Ok(hex::encode(bytes))
}

/// The hash written to the database and used for lookup.
pub(crate) fn hash(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

pub(crate) fn is_valid_id(value: &str) -> bool {
    value.len() == ID_BYTES * 2
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Default, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateTokenRequest {
    /// A human label for the deployment or consumer holding the token. It is
    /// never a secret and is safe to show in a list.
    name: Option<String>,
    /// Optional lifetime in days. A token without one stays valid until it is
    /// revoked, which is the easier rotation model.
    expires_in_days: Option<u32>,
}

impl CreateTokenRequest {
    fn validate(self) -> Result<(Option<String>, Option<i64>), ApiError> {
        let name = match self.name {
            None => None,
            Some(name) => {
                let name = name.trim().to_owned();
                if name.is_empty() {
                    None
                } else if name.chars().count() > MAX_NAME_CHARS {
                    return Err(ApiError::bad_request(
                        "invalid_token_name",
                        format!("A token name may be at most {MAX_NAME_CHARS} characters."),
                    ));
                } else if name.chars().any(char::is_control) {
                    return Err(ApiError::bad_request(
                        "invalid_token_name",
                        "A token name may not contain control characters.",
                    ));
                } else {
                    Some(name)
                }
            }
        };

        let expires_in_days = match self.expires_in_days {
            None => None,
            Some(0) => {
                return Err(ApiError::bad_request(
                    "invalid_token_expiry",
                    "expires_in_days must be at least one.",
                ));
            }
            Some(days) if days > MAX_EXPIRY_DAYS => {
                return Err(ApiError::bad_request(
                    "invalid_token_expiry",
                    format!("expires_in_days may be at most {MAX_EXPIRY_DAYS}."),
                ));
            }
            Some(days) => Some(i64::from(days) * 86_400),
        };
        Ok((name, expires_in_days))
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct CreatedTokenResponse {
    /// The public id used to list or revoke the token.
    id: String,
    /// The bearer secret. It is returned once and cannot be read again.
    token: String,
    name: Option<String>,
    created_at: i64,
    expires_at: Option<i64>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct TokenInfoResponse {
    id: String,
    name: Option<String>,
    created_at: i64,
    last_used_at: Option<i64>,
    expires_at: Option<i64>,
    revoked_at: Option<i64>,
    /// Whether the token would authenticate a request right now.
    active: bool,
}

impl TokenInfoResponse {
    fn from_row(row: ApiTokenRow, now: i64) -> Self {
        let active = row.is_active(now);
        Self {
            id: row.id,
            name: row.name,
            created_at: row.created_at,
            last_used_at: row.last_used_at,
            expires_at: row.expires_at,
            revoked_at: row.revoked_at,
            active,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct TokenListResponse {
    tokens: Vec<TokenInfoResponse>,
}

/// Create the first token when the instance has none.
///
/// This is deliberately unauthenticated only while there is no active token,
/// and only from loopback or the container network, and only when the operator
/// has not declared the API exposed. It is the local-first deployment path: a
/// fresh instance can be brought up with no environment file, and the consumer
/// exchanges the returned secret for whatever it keeps in its own
/// configuration.
///
/// The first caller wins. The local-only guard is best-effort, not a network
/// boundary: a published Docker port or userland proxy can make an outside
/// caller look like the bridge gateway. Do not publish the API port while no
/// token exists, or that caller can claim the instance and become its operator.
#[utoipa::path(
    post,
    path = "/api/v1/tokens/bootstrap",
    security(()),
    request_body = CreateTokenRequest,
    responses((status = 201, description = "The first token; its secret is shown once.", body = CreatedTokenResponse),
        (status = 400, description = "Invalid token request; the first token may not expire.", body = ErrorResponse),
        (status = 403, description = "The API is declared exposed; bootstrap is disabled.", body = ErrorResponse),
        (status = 409, description = "An API token has already been stored.", body = ErrorResponse))
)]
pub(crate) async fn bootstrap_token(
    State(state): State<AppState>,
    Extension(peer): Extension<RequestPeer>,
    body: Bytes,
) -> Result<(StatusCode, Json<CreatedTokenResponse>), ApiError> {
    if state.config().api_exposed {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "bootstrap_disabled",
            "This Atlas instance declares its API exposed; set ATLAS_API_TOKEN and use it to create tokens.",
        ));
    }
    let request: CreateTokenRequest = api::optional_json(&body)?;
    let (name, expiry) = request.validate()?;
    if expiry.is_some() {
        return Err(ApiError::bad_request(
            "invalid_token_expiry",
            "The first token cannot expire; create a replacement with an expiry after bootstrap.",
        ));
    }
    let now = now()?;

    let token = TokenSecret::generate().map_err(ApiError::internal)?;
    let created = state
        .store
        .create_first_token(&token.id, &token.hash, name.as_deref(), now)
        .await
        .map_err(ApiError::internal)?;
    if !created {
        return Err(ApiError::conflict(
            "bootstrap_closed",
            "This instance has already stored an API token; authenticate or set a new ATLAS_API_TOKEN.",
        ));
    }

    tracing::info!(
        token = %token.id,
        peer = ?peer.0,
        "created the bootstrap API token"
    );
    Ok((
        StatusCode::CREATED,
        Json(CreatedTokenResponse {
            id: token.id,
            token: token.secret,
            name,
            created_at: now,
            expires_at: None,
        }),
    ))
}

/// Create a replacement token with the current credential.
///
/// The new token is active immediately and the old one is not revoked. That
/// overlap is the point: update the consumer, verify the new token, then
/// revoke the old id.
#[utoipa::path(
    post,
    path = "/api/v1/tokens",
    request_body = CreateTokenRequest,
    responses((status = 201, description = "A new token; its secret is shown once.", body = CreatedTokenResponse),
        (status = 400, description = "Invalid token request.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 409, description = "The active-token limit was reached, or an expiring token would leave no non-expiring anchor.", body = ErrorResponse))
)]
pub(crate) async fn create_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<CreatedTokenResponse>), ApiError> {
    api::authorize(&state, &headers).await?;
    let request: CreateTokenRequest = api::optional_json(&body)?;
    let (name, expiry) = request.validate()?;
    let now = now()?;
    let expires_at = expiry.and_then(|seconds| now.checked_add(seconds));
    if expiry.is_some() && expires_at.is_none() {
        return Err(ApiError::internal("token expiry overflowed"));
    }

    let token = TokenSecret::generate().map_err(ApiError::internal)?;
    let inserted = state
        .store
        .insert_api_token(
            &token.id,
            &token.hash,
            name.as_deref(),
            now,
            expires_at,
            MAX_ACTIVE_TOKENS,
        )
        .await
        .map_err(ApiError::internal)?;
    match inserted {
        InsertApiToken::Created => {}
        InsertApiToken::Limit => {
            return Err(ApiError::conflict(
                "token_limit",
                format!(
                    "At most {MAX_ACTIVE_TOKENS} tokens may be active; revoke one before creating another."
                ),
            ));
        }
        InsertApiToken::PermanentRequired => {
            return Err(ApiError::conflict(
                "permanent_token_required",
                "An expiring token requires an active token without an expiry to remain.",
            ));
        }
    }

    tracing::info!(token = %token.id, "created an API token");
    Ok((
        StatusCode::CREATED,
        Json(CreatedTokenResponse {
            id: token.id,
            token: token.secret,
            name,
            created_at: now,
            expires_at,
        }),
    ))
}

/// List token metadata. Secrets and hashes are never part of this answer.
#[utoipa::path(
    get,
    path = "/api/v1/tokens",
    responses((status = 200, description = "Every stored token, including revoked and expired ones.", body = TokenListResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse))
)]
pub(crate) async fn list_tokens(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<TokenListResponse>, ApiError> {
    api::authorize(&state, &headers).await?;
    let now = now()?;
    let rows = state
        .store
        .list_api_tokens()
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(TokenListResponse {
        tokens: rows
            .into_iter()
            .map(|row| TokenInfoResponse::from_row(row, now))
            .collect(),
    }))
}

/// Revoke one token by its public id.
///
/// The last active token cannot be revoked: without a stored credential the
/// instance falls back to local bootstrap, and allowing that through the API
/// would turn an accidental rotation into a weaker authentication mode.
#[utoipa::path(
    delete,
    path = "/api/v1/tokens/{id}",
    params(("id" = String, Path, description = "The public token id.")),
    responses((status = 204, description = "The token is revoked."),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such token.", body = ErrorResponse),
        (status = 409, description = "This is the last active token, or the last non-expiring token beside expiring ones.", body = ErrorResponse))
)]
pub(crate) async fn revoke_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    api::authorize(&state, &headers).await?;
    if !is_valid_id(&id) {
        return Err(token_not_found());
    }
    let now = now()?;
    match state
        .store
        .revoke_api_token(&id, now)
        .await
        .map_err(ApiError::internal)?
    {
        RevokeApiToken::NotFound => Err(token_not_found()),
        RevokeApiToken::Revoked => {
            tracing::info!(token = %id, "revoked an API token");
            Ok(StatusCode::NO_CONTENT)
        }
        RevokeApiToken::LastActive => Err(ApiError::conflict(
            "last_token",
            "The last active token cannot be revoked; create a replacement first.",
        )),
        RevokeApiToken::LastPermanent => Err(ApiError::conflict(
            "last_permanent_token",
            "The last token without an expiry cannot be revoked while every other active token expires; create another non-expiring replacement first.",
        )),
    }
}

fn token_not_found() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "token_not_found",
        "The API token was not found.",
    )
}

fn now() -> Result<i64, ApiError> {
    crate::unix_now().map_err(ApiError::internal)
}

#[cfg(test)]
mod tests {
    use super::{CreateTokenRequest, TokenSecret, hash, is_valid_id};

    #[test]
    fn a_generated_secret_is_not_stored_in_plain_text() {
        let token = TokenSecret::generate().unwrap();
        assert!(token.secret.starts_with(super::TOKEN_PREFIX));
        assert_eq!(token.hash, hash(&token.secret));
        assert_ne!(token.hash, token.secret);
        assert_eq!(token.hash.len(), 64);
        assert!(is_valid_id(&token.id));
    }

    #[test]
    fn token_ids_and_names_are_validated() {
        assert!(!is_valid_id("short"));
        assert!(!is_valid_id("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"));
        assert!(!is_valid_id(&"A".repeat(32)), "ids are lowercase");
        assert!(is_valid_id(&"a".repeat(32)));

        let request = CreateTokenRequest {
            name: Some("  consumer  ".to_owned()),
            expires_in_days: Some(30),
        };
        assert_eq!(
            request.validate().unwrap(),
            (Some("consumer".to_owned()), Some(30 * 86_400))
        );

        let empty = CreateTokenRequest {
            name: Some("   ".to_owned()),
            expires_in_days: None,
        };
        assert_eq!(empty.validate().unwrap(), (None, None));

        for days in [0, super::MAX_EXPIRY_DAYS + 1] {
            let request = CreateTokenRequest {
                name: None,
                expires_in_days: Some(days),
            };
            assert!(request.validate().is_err(), "accepted {days}");
        }

        let request = CreateTokenRequest {
            name: Some("bad\nname".to_owned()),
            expires_in_days: None,
        };
        assert!(request.validate().is_err());
    }
}
