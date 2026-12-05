// SPDX-License-Identifier: AGPL-3.0-only
//! The credential check (steps 3 to 13 of the list in `edge`), the store selection of the
//! store routes, the per-credential bucket, the per-user caps, the bookkeeping writes, and
//! the 60-second re-check of long transfers.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use knoggin_core::time::{MILLIS_PER_DAY, Timestamp};
use knoggin_core::{Sensitive, StoreId, UserId};
use knoggin_crypto::token::{API_KEY_PREFIX, hash_secret};
use knoggin_state::record::{
    Account, ApiKey, DeletedBy, Permission, Session, StoreKey, StoreRecord, User, utc_day,
};
use knoggin_state::removal;
use knoggin_state::users::LOCAL_IDENTITY;
use knoggin_state::{ApiKeys, NewStore, NewUser, StateError, Versioned};
use uuid::Uuid;

use super::access::StoreRole;
use super::limits::{Cap, CredentialKey};
use super::oauth::{Identity, Provider, Refusal, Resource, email_matches};
use super::{Arrival, AuthMode, EdgeState, Role};
use crate::ctx::{
    CredentialKind, CredentialRef, Permissions, RequestContext, create_namespace_header, headers,
    namespace_header,
};
use crate::error::{ApiError, Code};
use crate::local::SESSION_PREFIX;
use crate::store_api::export_file_name;

/// How often an export, an import or an event stream re-runs the credential check.
const RECHECK_EVERY: Duration = Duration::from_secs(60);

/// A key that expires within this many milliseconds, or within half its lifetime when that
/// is shorter, gets `Knoggin-Key-Expires`.
const EXPIRY_WARNING_MS: i64 = 14 * MILLIS_PER_DAY;

const HOUR_MS: i64 = 3_600_000;

/// The credential a request was resolved by.
#[derive(Clone)]
pub enum Credential {
    /// The daemon's Unix socket without an `Authorization` header.
    Local,
    /// A local web session, by the SHA-256 of its token.
    LocalSession([u8; 32]),
    /// An API key, with the SHA-256 of its whole string.
    ApiKey(Box<Versioned<ApiKey>>, [u8; 32]),
    /// An OAuth access token, by its SHA-256.
    Oauth([u8; 32]),
    /// A browser session made by web sign-in, by the SHA-256 of the cookie value, with
    /// its record.
    Cookie([u8; 32], Box<Versioned<Session>>),
    /// A server with sign-in off and no credential.
    None,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::Local => "local",
            Self::LocalSession(_) => "local_session",
            Self::ApiKey(..) => "api_key",
            Self::Oauth(_) => "oauth",
            Self::Cookie(..) => "cookie",
            Self::None => "none",
        };
        f.write_str(kind)
    }
}

impl Credential {
    /// The kind and ID for logs, rate limits and `savedBy`.
    pub fn reference(&self, user: knoggin_core::UserId) -> CredentialRef {
        match self {
            Self::Local => CredentialRef {
                kind: CredentialKind::Local,
                id: None,
            },
            Self::LocalSession(_) => CredentialRef {
                kind: CredentialKind::Session,
                id: Some(user.uuid()),
            },
            Self::ApiKey(k, _) => CredentialRef {
                kind: CredentialKind::ApiKey,
                id: Some(k.value.id),
            },
            Self::Oauth(_) => CredentialRef {
                kind: CredentialKind::Oauth,
                id: Some(user.uuid()),
            },
            Self::Cookie(..) => CredentialRef {
                kind: CredentialKind::Session,
                id: Some(user.uuid()),
            },
            Self::None => CredentialRef {
                kind: CredentialKind::None,
                id: None,
            },
        }
    }

    /// Whether this credential reaches the control routes: the socket, a session, or none.
    pub fn is_control(&self) -> bool {
        match self {
            Self::Local | Self::LocalSession(_) | Self::Cookie(..) | Self::None => true,
            Self::ApiKey(..) | Self::Oauth(_) => false,
        }
    }

    /// The API key and its hash, for the steps that only an API key takes.
    fn api_key(&self) -> Option<(&Versioned<ApiKey>, &[u8; 32])> {
        match self {
            Self::ApiKey(k, hash) => Some((k, hash)),
            Self::Local
            | Self::LocalSession(_)
            | Self::Oauth(_)
            | Self::Cookie(..)
            | Self::None => None,
        }
    }

    fn bucket(&self) -> Option<CredentialKey> {
        match self {
            Self::Local => None,
            Self::LocalSession(h) => Some(CredentialKey::LocalSession(*h)),
            Self::ApiKey(k, _) => Some(CredentialKey::Key(k.value.id)),
            Self::Oauth(h) => Some(CredentialKey::Token(*h)),
            Self::Cookie(h, _) => Some(CredentialKey::Cookie(*h)),
            Self::None => Some(CredentialKey::None),
        }
    }
}

/// Who a request is, after the credential check. Control routes read it from the request
/// extensions.
#[derive(Debug, Clone)]
pub struct Caller {
    /// The user's record as read for this request.
    pub user: Versioned<User>,
    /// The credential.
    pub credential: Credential,
    /// Worked out for this request.
    pub is_admin: bool,
    /// An API key's listing copy, when this request was the key's first use of the UTC day
    /// and so compared the two copies.
    pub key_twin: Option<Versioned<StoreKey>>,
    /// An API key of a shared app: the app. Its requests count toward the app's limits,
    /// not its owner's.
    pub shared_app: Option<StoreId>,
    /// This request's route lets a server admin act on any store
    /// (`access::server_admin_may`), and the caller is one.
    pub server_admin_route: bool,
}

impl Caller {
    /// Whose rate bucket and caps the request counts toward: a shared app's own for its
    /// keys, else the user's.
    pub(crate) fn limited_as(&self) -> Account {
        match self.shared_app {
            Some(app) => Account::SharedApp(app),
            None => Account::Owner(self.user.value.id),
        }
    }
}

/// Whether a request carries a credential that this mode reads: an `Authorization` header,
/// or in mode `oauth` the session cookie named `session_cookie` (step 8). Any other cookie,
/// the login cookie included, is no credential, so a request with only such a cookie is
/// charged to the fixed listener's bucket at step 1.
pub(super) fn sends_credential(map: &HeaderMap, session_cookie: Option<&str>) -> bool {
    map.contains_key(header::AUTHORIZATION)
        || session_cookie.is_some_and(|name| cookie_value(map, name).is_some_and(|v| !v.is_empty()))
}

/// What a request presented, kept so that a transfer can be checked again.
#[derive(Clone)]
struct Presented {
    arrival: Arrival,
    bearer: Option<Sensitive<String>>,
    malformed: bool,
    /// See [`sends_credential`].
    sent: bool,
    /// The session cookie (step 8): mode `oauth`, no `Authorization` header, on the
    /// fixed listener, the key-only socket or the public listener.
    cookie: Option<Sensitive<String>>,
    /// A request that is not `GET` or `HEAD` and lacks `X-Knoggin-UI: 1`.
    bare_write: bool,
    /// The router's client address, for the bucket per address.
    client: Option<super::ClientAddr>,
    /// The address the request went to: which audiences an access token may name.
    resource: Resource,
}

/// The value of the cookie `name`, from every `Cookie` header.
pub(crate) fn cookie_value(map: &HeaderMap, name: &str) -> Option<String> {
    map.get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.trim().to_owned())
}

impl Presented {
    fn read(arrival: Arrival, request: &Request, session_cookie: Option<&str>) -> Self {
        let map = request.headers();
        let method = request.method();
        let mut p = Self::headers(arrival, map, session_cookie);
        if p.bearer.is_none()
            && !p.malformed
            && matches!(
                p.arrival,
                Arrival::Fixed { .. } | Arrival::KeySocket | Arrival::Public
            )
            && let Some(name) = session_cookie
        {
            p.cookie = cookie_value(map, name)
                .filter(|v| !v.is_empty())
                .map(Sensitive::new);
        }
        p.client = request.extensions().get::<super::ClientAddr>().copied();
        p.resource = Resource::of(request.uri().path());
        p.bare_write = method != Method::GET
            && method != Method::HEAD
            && map.get("x-knoggin-ui").is_none_or(|v| v != "1");
        p
    }

    fn headers(arrival: Arrival, map: &HeaderMap, session_cookie: Option<&str>) -> Self {
        let mut values = map.get_all(header::AUTHORIZATION).iter();
        let (bearer, malformed) = match (values.next(), values.next()) {
            (None, _) => (None, false),
            // The scheme is case-insensitive (RFC 9110, section 11.1).
            (Some(v), None) => match v
                .to_str()
                .ok()
                .and_then(|t| t.split_once(' '))
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map(|(_, t)| t.trim())
            {
                Some(t) if !t.is_empty() => (Some(Sensitive::new(t.to_owned())), false),
                _ => (None, true),
            },
            (Some(_), Some(_)) => (None, true),
        };
        Self {
            arrival,
            bearer,
            malformed,
            sent: sends_credential(map, session_cookie),
            cookie: None,
            bare_write: false,
            client: None,
            resource: Resource::Rest,
        }
    }
}

/// How a control route may be reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    /// Needs no credential.
    Open,
    /// `GET /v1/session`: runs the later steps when a credential is sent.
    Session,
    /// Works while the account is scheduled for deletion by its owner.
    WhileDeleted,
    /// Needs an admin.
    Admin,
    /// Every other control route.
    Control,
}

fn access(method: &Method, path: &str) -> Access {
    match (method, path) {
        (
            &Method::GET,
            "/healthz"
            | "/readyz"
            | "/v1/openapi.json"
            | "/auth/login"
            | "/auth/callback"
            | "/.well-known/oauth-protected-resource"
            | "/.well-known/oauth-protected-resource/mcp"
            | "/.well-known/oauth-protected-resource/mcp/plugin",
        )
        | (&Method::POST, "/v1/local/session") => Access::Open,
        (&Method::GET, "/v1/session") => Access::Session,
        (&Method::POST, "/v1/account/undelete" | "/auth/logout" | "/v1/local/browser-code")
        | (&Method::DELETE, "/v1/account") => Access::WhileDeleted,
        _ if path.starts_with("/v1/users") || path.starts_with("/v1/admin/") => Access::Admin,
        _ => Access::Control,
    }
}

/// The user's stored email, when it is verified.
pub(crate) fn stored_verified(u: &User) -> Option<&str> {
    u.email
        .as_ref()
        .filter(|_| u.email_verified)
        .map(|e| e.expose().as_str())
}

/// `permission_denied` with the reason `not_allowed`: the allow-list refuses the email.
pub(crate) fn not_allowed() -> ApiError {
    ApiError::permission_denied("This account is not allowed to use Knoggin here")
        .with_reason("not_allowed")
}

/// An access token that failed a check (its kind is logged, never the token), or a
/// provider that cannot be used now.
fn token_refused(r: Refusal) -> ApiError {
    match r {
        Refusal::Invalid(kind) => {
            tracing::info!(
                kind = "token_refused",
                reason = kind,
                "an access token was refused"
            );
            // A token for another of this server's addresses says so.
            if kind == "aud" {
                unauthenticated().with_reason("wrong_address")
            } else {
                unauthenticated()
            }
        }
        Refusal::Unavailable => ApiError::new(
            Code::Unavailable,
            "The identity provider cannot be reached; try again shortly",
        )
        .with_retry_after(60),
    }
}

fn unauthenticated() -> ApiError {
    ApiError::new(
        Code::Unauthenticated,
        "The credential is missing, unknown, expired or revoked",
    )
}

/// The answer to a state database error: `unavailable`, or `internal` for a fault.
pub(crate) fn state_error(e: StateError) -> ApiError {
    match e {
        StateError::Unavailable(_) | StateError::Conflict => ApiError::unavailable(1),
        other => {
            let kind = match other {
                StateError::Corrupt(what) | StateError::Invalid(what) => what,
                _ => "state",
            };
            tracing::error!(kind, "a state database call failed");
            ApiError::internal()
        }
    }
}

impl EdgeState {
    /// Steps 3 to 11 for one request. `Ok(None)` is a request without any credential.
    /// `touch` is false for the re-check of an open transfer, which must not keep a
    /// session alive.
    async fn resolve(
        &self,
        p: &Presented,
        access: Access,
        touch: bool,
    ) -> Result<Option<Caller>, ApiError> {
        let inner = self.inner();
        let now = self.now();
        let oauth = inner.oauth.as_deref();
        let local_role = inner.config.role == Role::Local;
        // An access token's identity, for the user and the allow-list.
        let mut token: Option<Identity> = None;
        let mut key_twin = None;
        // Steps 3 to 9.
        let credential = if p.malformed {
            return Err(unauthenticated());
        } else if let Some(bearer) = &p.bearer {
            let value = bearer.expose();
            if value.starts_with(SESSION_PREFIX) {
                // Step 5: only on the daemon's local web listener.
                let local = inner
                    .local
                    .as_ref()
                    .filter(|_| matches!(p.arrival, Arrival::Web { .. }));
                let hash = local
                    .and_then(|l| l.check(value, now, touch))
                    .ok_or_else(unauthenticated)?;
                Credential::LocalSession(hash)
            } else if let Some(random) = value.strip_prefix(API_KEY_PREFIX) {
                // Step 6.
                if random.len() != 43
                    || !random
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return Err(unauthenticated());
                }
                let hash = hash_secret(value);
                let key = inner
                    .api_keys
                    .get(&hash)
                    .await
                    .map_err(state_error)?
                    .filter(|k| k.value.is_active(now))
                    .ok_or_else(unauthenticated)?;
                // Once a UTC day, the key's two copies must agree: one changed or put back
                // alone stops the key.
                if key.value.last_used_day.as_deref() != Some(utc_day(now).as_str()) {
                    let twin = inner.api_keys.twin(&key.value).await.map_err(state_error)?;
                    if !ApiKeys::copies_agree(&key.value, &hash, twin.as_ref().map(|t| &t.value)) {
                        tracing::warn!(
                            kind = "key_copies_disagree",
                            "the two copies of an API key disagree; the key is refused"
                        );
                        return Err(unauthenticated());
                    }
                    key_twin = twin;
                }
                Credential::ApiKey(Box::new(key), hash)
            } else {
                // Step 7. Mode `none` has nothing to check such a value against.
                let o = oauth.ok_or_else(unauthenticated)?;
                token = Some(
                    o.check_access(value, p.resource)
                        .await
                        .map_err(token_refused)?,
                );
                Credential::Oauth(hash_secret(value))
            }
        } else if p.arrival == Arrival::Socket {
            // Step 4.
            Credential::Local
        } else if let Some(cookie) = &p.cookie {
            // Step 8. A cookie is read in mode `oauth` only.
            let hash = hash_secret(cookie.expose());
            let session = self.cookie_session(&hash, now, touch).await?;
            if p.bare_write {
                return Err(ApiError::permission_denied(
                    "A write from a browser session needs the header X-Knoggin-UI: 1",
                ));
            }
            Credential::Cookie(hash, Box::new(session))
        } else if inner.config.role == Role::Server && inner.config.auth_mode == AuthMode::None {
            // Step 9.
            Credential::None
        } else {
            return Ok(None);
        };
        // On a local install each identity is checked by its own verified email: the
        // token's, or the one the session stored at sign-in.
        if local_role && let Some(o) = oauth {
            let email = match &credential {
                Credential::Oauth(_) => Some(token.as_ref().and_then(Identity::verified_email)),
                Credential::Cookie(_, s) => {
                    Some(s.value.email.as_ref().map(|e| e.expose().as_str()))
                }
                _ => None,
            };
            if let Some(email) = email
                && !email.is_some_and(|e| o.config.allowed(e))
            {
                return Err(not_allowed());
            }
        }
        // An API key's store, read here for its user and by step 11 for its deletion mark.
        let mut key_store = None;
        let mut user = match (&credential, &token, oauth) {
            (Credential::Oauth(_), Some(id), Some(o)) if !local_role => {
                self.token_user(o, id).await?
            }
            _ => {
                let user_id = match &credential {
                    // A key acts for its store. A shared app can change hands, so the store
                    // names the user, and the key's own `user_id` is only a hint for the
                    // one-read lookup.
                    Credential::ApiKey(k, _) => {
                        let stores = &inner.stores;
                        let store = match stores
                            .get_of_for_access(k.value.user_id, k.value.store_id)
                            .await
                            .map_err(state_error)?
                        {
                            Some(s) => s,
                            None => stores
                                .get_for_access(k.value.store_id)
                                .await
                                .map_err(state_error)?
                                .ok_or_else(unauthenticated)?,
                        };
                        let user_id = store.value.user_id;
                        key_store = Some(store);
                        user_id
                    }
                    Credential::Cookie(_, s) => s.value.user_id,
                    Credential::Local
                    | Credential::LocalSession(_)
                    | Credential::Oauth(_)
                    | Credential::None => inner.local_user.ok_or_else(ApiError::internal)?,
                };
                inner
                    .users
                    .get(user_id)
                    .await
                    .map_err(state_error)?
                    .ok_or_else(unauthenticated)?
            }
        };
        // A shared app whose owner is marked deleted was not handed on by the removal: the
        // key's request finishes that, then acts for the app's new owner.
        if let Some(store) = &key_store
            && user.value.deleted_at_ms.is_some()
            && removal::repair(&inner.removal, &store.value, now)
                .await
                .map_err(state_error)?
        {
            let store = inner
                .stores
                .get_for_access(store.value.id)
                .await
                .map_err(state_error)?
                .ok_or_else(unauthenticated)?;
            user = inner
                .users
                .get(store.value.user_id)
                .await
                .map_err(state_error)?
                .ok_or_else(unauthenticated)?;
            key_store = Some(store);
        }
        if user.value.issuer == LOCAL_IDENTITY {
            // On a server with sign-in on the local identity is nobody's: a key it holds was
            // made while sign-in was off, and switching sign-in on retires it.
            if !local_role && inner.config.auth_mode == AuthMode::Oauth {
                return Err(unauthenticated());
            }
            user = self.keep_personal_store(user).await?;
        }
        // Step 10.
        if user.value.deleted_at_ms.is_some() {
            match user.value.deleted_by {
                Some(DeletedBy::Admin) => {
                    return Err(ApiError::permission_denied(
                        "This account was removed by an admin",
                    )
                    .with_reason("account_removed"));
                }
                _ if access != Access::WhileDeleted && access != Access::Session => {
                    return Err(ApiError::store_deleting());
                }
                _ => {}
            }
        }
        // On a server, unless sign-up is open, the allow-list on the stored verified email,
        // which a token with a verified email has just refreshed.
        if !local_role && !self.allowed_on_server(&user.value) {
            return Err(not_allowed());
        }
        // Step 11 for an API key: its store must be live.
        if let Some(store) = &key_store
            && store.value.deleted_at_ms.is_some()
        {
            return Err(ApiError::store_deleting());
        }
        let is_admin = self.is_admin(&user.value);
        let shared_app = key_store.filter(|s| s.value.shared).map(|s| s.value.id);
        Ok(Some(Caller {
            user,
            credential,
            is_admin,
            key_twin,
            shared_app,
            server_admin_route: false,
        }))
    }

    pub(crate) fn allowed_on_server(&self, user: &User) -> bool {
        self.inner().oauth.as_ref().is_none_or(|o| {
            o.config.open_sign_up
                || stored_verified(user).is_some_and(|email| o.config.allowed(email))
        })
    }

    /// Step 8 up to the UI header: the session of a cookie value's hash, unless it is
    /// missing, past `auth.session_max_days` or idle past `auth.session_idle_hours`.
    async fn cookie_session(
        &self,
        hash: &[u8; 32],
        now: i64,
        touch: bool,
    ) -> Result<Versioned<Session>, ApiError> {
        let inner = self.inner();
        let o = inner.oauth.as_ref().ok_or_else(unauthenticated)?;
        let session = inner
            .sessions
            .get(hash)
            .await
            .map_err(state_error)?
            .ok_or_else(unauthenticated)?;
        let max = i64::from(o.config.session_max_days).saturating_mul(MILLIS_PER_DAY);
        let idle = i64::from(o.config.session_idle_hours).saturating_mul(HOUR_MS);
        if now.saturating_sub(session.value.created_ms) > max
            || now.saturating_sub(session.value.last_seen_ms) > idle
        {
            return Err(unauthenticated());
        }
        if touch && inner.sessions.touch(hash, &session, now).await.is_err() {
            tracing::debug!(kind = "bookkeeping", "last_seen_ms not written");
        }
        Ok(session)
    }

    /// The server's user of an access token, created on first sight when the token
    /// carries a verified email that the allow-list admits. A newer verified email is
    /// the one checked now; the stored copy follows with a bookkeeping write, which also
    /// fills the email index for a user who is not in it yet.
    async fn token_user(&self, o: &Provider, id: &Identity) -> Result<Versioned<User>, ApiError> {
        let users = &self.inner().users;
        let verified = id.verified_email();
        if let Some(mut user) = users
            .find(&o.config.issuer, id.subject.expose())
            .await
            .map_err(state_error)?
        {
            if let Some(email) = verified
                && (stored_verified(&user.value) != Some(email) || user.value.email_hash.is_none())
            {
                if users.note_email(&user, email).await.is_err() {
                    tracing::debug!(kind = "bookkeeping", "a newer email was not written");
                }
                user.value.email = Some(Sensitive::new(email.to_owned()));
                user.value.email_verified = true;
            }
            return Ok(user);
        }
        let refused = || {
            ApiError::permission_denied(format!(
                "Sign in at {} once, then connect again",
                o.public_url
            ))
        };
        let email = verified.ok_or_else(refused)?;
        if !o.config.allowed(email) {
            return Err(refused());
        }
        self.create_user(&o.config.issuer, id).await
    }

    /// Creates the user of a sign-in identity with its personal store, in one write; two
    /// requests for a new person at once create one user.
    pub(crate) async fn create_user(
        &self,
        issuer: &str,
        id: &Identity,
    ) -> Result<Versioned<User>, ApiError> {
        let inner = self.inner();
        let store = StoreId::from_uuid(Uuid::now_v7());
        let (user, _) = inner
            .users
            .create(
                NewUser {
                    id: UserId::from_uuid(Uuid::now_v7()),
                    issuer: issuer.to_owned(),
                    subject: id.subject.clone(),
                    email: id.email.clone(),
                    email_verified: id.email_verified,
                    name: id.name.clone(),
                },
                NewStore {
                    id: store,
                    name: Sensitive::new("Personal".into()),
                },
                self.now(),
            )
            .await
            .map_err(state_error)?;
        Ok(user)
    }

    /// Whether `user` is an admin, decided from the config now: the one local user of the
    /// daemon or of a server with sign-in off, a subject in `auth.admin_subjects`, or a
    /// stored verified email in `auth.admin_emails`. On a server with sign-in on, a record
    /// with the issuer `local` is no admin.
    pub(crate) fn is_admin(&self, user: &User) -> bool {
        if user.issuer == LOCAL_IDENTITY {
            let config = &self.inner().config;
            return config.role == Role::Local || config.auth_mode == AuthMode::None;
        }
        let Some(o) = &self.inner().oauth else {
            return false;
        };
        (user.issuer == o.config.issuer
            && o.config
                .admin_subjects
                .iter()
                .any(|s| s == user.subject.expose()))
            || stored_verified(user).is_some_and(|e| email_matches(e, &o.config.admin_emails, &[]))
    }

    /// The name of the session cookie, in mode `oauth`.
    pub(super) fn session_cookie(&self) -> Option<&'static str> {
        self.inner().oauth.as_ref().map(|o| o.cookies().session)
    }

    /// The daemon's erase step removes a personal store whose user deleted their data; the
    /// next request makes a new, empty one, which also clears the deletion mark.
    async fn keep_personal_store(
        &self,
        user: Versioned<User>,
    ) -> Result<Versioned<User>, ApiError> {
        let inner = self.inner();
        let personal = inner
            .stores
            .get_of_for_access(user.value.id, user.value.personal_store_id)
            .await
            .map_err(state_error)?;
        if personal.is_some() {
            return Ok(user);
        }
        let store = NewStore {
            id: StoreId::from_uuid(Uuid::now_v7()),
            name: Sensitive::new("Personal".into()),
        };
        match inner
            .users
            .replace_personal_store(&user, store, self.now())
            .await
        {
            Ok(user) => Ok(user),
            // Another request replaced it first.
            Err(StateError::Conflict) => inner
                .users
                .get(user.value.id)
                .await
                .map_err(state_error)?
                .ok_or_else(unauthenticated),
            Err(e) => Err(state_error(e)),
        }
    }

    /// Charges a refused credential to the daemon's fixed bucket or the router's bucket
    /// per address (step 1).
    fn refused(&self, p: &Presented, e: ApiError) -> ApiError {
        if p.sent
            && let Err(limited) = self.charge_address(&p.arrival, p.client)
        {
            return limited;
        }
        e
    }

    /// Step 6's `Knoggin-Key-Expires` value, for an API key that expires within 14 days, or
    /// within half its lifetime when that is shorter.
    fn key_expires(&self, credential: &Credential) -> Option<HeaderValue> {
        let (k, _) = credential.api_key()?;
        let lifetime = k.value.key_expires_ms - k.value.created_ms;
        if k.value.key_expires_ms - self.now() > EXPIRY_WARNING_MS.min(lifetime / 2) {
            return None;
        }
        let text = Timestamp::from_millis(k.value.key_expires_ms).to_rfc3339()?;
        HeaderValue::from_str(&text).ok()
    }

    /// Step 12, the bucket per credential and, on the router, the bucket per user.
    fn rate_limit(&self, caller: &Caller) -> Result<(), ApiError> {
        if let Some(key) = caller.credential.bucket() {
            self.inner().per_credential.take(&key, "credential")?;
        }
        match &self.inner().per_user {
            Some(b) => b.take(&caller.limited_as(), "user"),
            None => Ok(()),
        }
    }

    /// The bookkeeping writes of a request that passed the whole check; conflicts and
    /// failures are ignored. A shared app's key leaves its owner's last active day alone:
    /// it is the app's activity, not theirs.
    async fn bookkeeping(&self, caller: &Caller) {
        let inner = self.inner();
        let now = self.now();
        if caller.shared_app.is_none() && inner.users.touch_active(&caller.user, now).await.is_err()
        {
            tracing::debug!(kind = "bookkeeping", "last_active_day not written");
        }
        if let Some((k, hash)) = caller.credential.api_key()
            && inner
                .api_keys
                .touch_used(k, hash, now, caller.key_twin.as_ref())
                .await
                .is_err()
        {
            tracing::debug!(kind = "bookkeeping", "last_used_day not written");
        }
    }

    /// The store a store route acts on (step 11), with the export's `store` parameter, and
    /// what the caller is in it.
    async fn select_store(
        &self,
        caller: &Caller,
        map: &HeaderMap,
        store_param: Option<&str>,
    ) -> Result<(Versioned<StoreRecord>, StoreRole), ApiError> {
        let header = {
            let mut values = map.get_all(&headers::STORE).iter();
            match (values.next(), values.next()) {
                (None, _) => None,
                (Some(v), None) => Some(v.to_str().unwrap_or("").to_owned()),
                (Some(_), Some(_)) => {
                    return Err(ApiError::invalid_argument(
                        "Knoggin-Store",
                        "the Knoggin-Store header may be sent once",
                    ));
                }
            }
        };
        let named = match &caller.credential {
            Credential::ApiKey(k, _) => match (header, store_param) {
                (Some(_), _) => {
                    return Err(ApiError::invalid_argument(
                        "Knoggin-Store",
                        "an API key reaches its own store only; do not send Knoggin-Store",
                    ));
                }
                (None, Some(_)) => {
                    return Err(ApiError::permission_denied(
                        "the store parameter is accepted only from a session",
                    ));
                }
                (None, None) => k.value.store_id,
            },
            Credential::Oauth(_) => match (header, store_param) {
                (Some(_), _) => {
                    return Err(ApiError::invalid_argument(
                        "Knoggin-Store",
                        "an access token reaches the personal store only; do not send Knoggin-Store",
                    ));
                }
                (None, Some(_)) => {
                    return Err(ApiError::permission_denied(
                        "the store parameter is accepted only from a session",
                    ));
                }
                (None, None) => caller.user.value.personal_store_id,
            },
            Credential::Local
            | Credential::LocalSession(_)
            | Credential::Cookie(..)
            | Credential::None => match (header, store_param) {
                (Some(_), Some(_)) => {
                    return Err(ApiError::invalid_argument(
                        "store",
                        "send the store parameter or the Knoggin-Store header, not both",
                    ));
                }
                (Some(text), None) => parse_store(&text, "Knoggin-Store")?,
                (None, Some(text)) => parse_store(text, "store")?,
                (None, None) => caller.user.value.personal_store_id,
            },
        };
        let (store, role) = self.store_access(caller, named, StoreRole::Viewer).await?;
        if store.value.deleted_at_ms.is_some() {
            return Err(ApiError::store_deleting());
        }
        Ok((store, role))
    }

    /// Steps 5 to 11 once more, for a transfer that is still open: the caller still has
    /// `least` in the store, and it is not deleted.
    async fn recheck(
        &self,
        p: &Presented,
        store: StoreId,
        least: StoreRole,
    ) -> Result<(), ApiError> {
        let caller = self
            .resolve(p, Access::Control, false)
            .await?
            .ok_or_else(unauthenticated)?;
        let (record, _) = self.store_access(&caller, store, least).await?;
        if record.value.deleted_at_ms.is_some() {
            return Err(ApiError::store_deleting());
        }
        Ok(())
    }
}

fn parse_store(text: &str, field: &str) -> Result<StoreId, ApiError> {
    Uuid::parse_str(text)
        .map(StoreId::from_uuid)
        .map_err(|_| ApiError::invalid_argument(field, "the store must be named by its ID"))
}

fn arrival(request: &Request) -> Result<Arrival, ApiError> {
    request
        .extensions()
        .get::<Arrival>()
        .cloned()
        .ok_or_else(ApiError::internal)
}

fn route(request: &Request) -> String {
    request.extensions().get::<MatchedPath>().map_or_else(
        || request.uri().path().to_owned(),
        |m| m.as_str().to_owned(),
    )
}

/// The check in front of the control routes and the mode routes.
pub(crate) async fn control(
    State(edge): State<EdgeState>,
    request: Request,
    next: Next,
) -> Response {
    let arrival = match arrival(&request) {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let access = access(request.method(), &route(&request));
    if access == Access::Open {
        // Step 1 for a route that needs no credential: a credential sent to it is never
        // checked, so on the fixed listener it is charged as a bare request is at entry.
        // A successful sign-in gives its token back (`signin::callback`).
        let client = request.extensions().get::<super::ClientAddr>().copied();
        if sends_credential(request.headers(), edge.session_cookie())
            && let Err(e) = edge.charge_address(&arrival, client)
        {
            return e.into_response();
        }
        return next.run(request).await;
    }
    let p = Presented::read(arrival, &request, edge.session_cookie());
    let resolved = edge.resolve(&p, access, true).await;
    let expires = match &resolved {
        Ok(Some(caller)) => edge.key_expires(&caller.credential),
        _ => None,
    };
    let mut response = control_steps(&edge, request, next, p, access, resolved).await;
    add_key_expires(&mut response, expires);
    response
}

/// The control check after step 11.
async fn control_steps(
    edge: &EdgeState,
    mut request: Request,
    next: Next,
    p: Presented,
    access: Access,
    resolved: Result<Option<Caller>, ApiError>,
) -> Response {
    if access == Access::Session {
        // The session route answers `signedIn: false` where a step would refuse.
        let seen = match resolved {
            Ok(Some(caller)) => match edge.rate_limit(&caller) {
                Ok(()) => {
                    edge.bookkeeping(&caller).await;
                    SessionSeen::Caller(Box::new(caller))
                }
                Err(e) => return e.into_response(),
            },
            Ok(None) => SessionSeen::Nobody,
            Err(e) => match signed_out_reason(&e) {
                Some(reason) => {
                    let charged = edge.refused(&p, e);
                    if charged.code == Code::RateLimited {
                        return charged.into_response();
                    }
                    SessionSeen::SignedOut(reason)
                }
                None => return e.into_response(),
            },
        };
        request.extensions_mut().insert(seen);
        return next.run(request).await;
    }
    let mut caller = match resolved {
        Ok(Some(c)) => c,
        Ok(None) => return edge.refused(&p, unauthenticated()).into_response(),
        Err(e) => return edge.refused(&p, e).into_response(),
    };
    caller.server_admin_route = caller.is_admin
        && super::access::server_admin_may(request.method().as_str(), &route(&request));
    // Step 12, by credential and by user.
    if let Err(e) = edge.rate_limit(&caller) {
        return e.into_response();
    }
    let _in_flight = match edge.inner().caps.take(caller.limited_as(), Cap::InFlight) {
        Ok(g) => g,
        Err(e) => return e.into_response(),
    };
    // Step 13: control routes need the socket, a session, or sign-in off.
    if !caller.credential.is_control() {
        return ApiError::permission_denied("This credential reaches memories only")
            .into_response();
    }
    if access == Access::Admin && !caller.is_admin {
        return ApiError::permission_denied("This route needs an admin").into_response();
    }
    edge.bookkeeping(&caller).await;
    request.extensions_mut().insert(caller);
    next.run(request).await
}

/// Puts `Knoggin-Key-Expires` on every answer to a request whose API key expires soon.
fn add_key_expires(response: &mut Response, expires: Option<HeaderValue>) {
    if let Some(value) = expires {
        response.headers_mut().insert("knoggin-key-expires", value);
    }
}

/// What the session route learned about the request's credential.
#[derive(Debug, Clone)]
pub(crate) enum SessionSeen {
    /// A credential that passed.
    Caller(Box<Caller>),
    /// No credential.
    Nobody,
    /// A credential that was refused, with the `signedOutReason`.
    SignedOut(&'static str),
}

fn signed_out_reason(e: &ApiError) -> Option<&'static str> {
    match (e.code, e.reason) {
        (Code::Unauthenticated, Some("wrong_address")) => Some("wrong_address"),
        (Code::Unauthenticated | Code::StoreDeleting, _) => Some("expired"),
        (Code::PermissionDenied, Some(r @ ("account_removed" | "not_allowed"))) => Some(r),
        _ => None,
    }
}

/// The check in front of the store routes: the credential, the store, the context.
pub(crate) async fn store(
    State(edge): State<EdgeState>,
    mut request: Request,
    next: Next,
) -> Response {
    let started = std::time::Instant::now();
    let route = route(&request);
    let mut expires = None;
    let prepared = prepare(&edge, &mut request, &route, &mut expires).await;
    let mut response = match prepared {
        Ok(prepared) => {
            let mut response = run(&edge, request, next, prepared).await;
            add_key_expires(&mut response, expires);
            return response;
        }
        Err(e) => e.into_response(),
    };
    add_key_expires(&mut response, expires);
    // The store layer logs and counts the requests it runs; these never reach it.
    let code = response
        .extensions()
        .get::<ApiError>()
        .map_or("ok", |e| e.code.as_str());
    tracing::info!(
        route = %route,
        status = response.status().as_u16(),
        code,
        duration_ms = started.elapsed().as_millis() as u64,
        "request"
    );
    metrics::counter!("knoggin_requests_total", "route" => route.clone(), "code" => code)
        .increment(1);
    metrics::histogram!("knoggin_request_seconds", "route" => route)
        .record(started.elapsed().as_secs_f64());
    response
}

struct Prepared {
    store: Versioned<StoreRecord>,
    /// What the re-check of a transfer asks of the caller.
    least: StoreRole,
    presented: Presented,
    guards: Vec<super::limits::CapGuard>,
    transfer: Option<Cap>,
}

/// Steps 3 to 12 of a store route; `expires` is set once an API key passed.
async fn prepare(
    edge: &EdgeState,
    request: &mut Request,
    route: &str,
    expires: &mut Option<HeaderValue>,
) -> Result<Prepared, ApiError> {
    let arrival = arrival(request)?;
    let p = Presented::read(arrival, request, edge.session_cookie());
    let caller = match edge.resolve(&p, Access::Control, true).await {
        Ok(Some(c)) => c,
        Ok(None) => return Err(edge.refused(&p, unauthenticated())),
        Err(e) => return Err(edge.refused(&p, e)),
    };
    *expires = edge.key_expires(&caller.credential);
    let transfer = match route {
        "/v1/export" => Some(Cap::Export),
        "/v1/import" => Some(Cap::Import),
        "/v1/ui/events" => Some(Cap::Events),
        _ => None,
    };
    let store_param = match transfer {
        Some(Cap::Export) => export_store_param(request.uri().query())?,
        _ => None,
    };
    let (store, role) = edge
        .select_store(&caller, request.headers(), store_param.as_deref())
        .await?;
    edge.rate_limit(&caller)?;
    let user = caller.user.value.id;
    let counted = caller.limited_as();
    let mut guards = vec![edge.inner().caps.take(counted, Cap::InFlight)?];
    if let Some(cap) = transfer {
        guards.push(edge.inner().caps.take(counted, cap)?);
    }
    // A key's permissions are its own; a person's follow their role in the store.
    let permissions = match &caller.credential {
        Credential::ApiKey(k, _) if !k.value.permissions.contains(&Permission::Write) => {
            Permissions::READ
        }
        Credential::ApiKey(..) => Permissions::READ_WRITE,
        Credential::Local
        | Credential::LocalSession(_)
        | Credential::Oauth(_)
        | Credential::Cookie(..)
        | Credential::None => {
            if role >= StoreRole::Editor {
                Permissions::READ_WRITE
            } else {
                Permissions::READ
            }
        }
    };
    let ctx = RequestContext {
        request_id: crate::trace::request_id(request).unwrap_or_else(Uuid::now_v7),
        user_id: user,
        store_id: store.value.id,
        permissions,
        credential: caller.credential.reference(user),
        default_namespace: namespace_header(request.headers())?,
        client: None,
        create_namespace: create_namespace_header(
            request.headers(),
            request.method(),
            request.uri().path(),
        )?,
    };
    edge.bookkeeping(&caller).await;
    request.extensions_mut().insert(ctx);
    // The edge's own routes with no store ID (`access::SELECTED_HERE`) read who asks.
    request.extensions_mut().insert(caller);
    request.extensions_mut().insert(crate::ctx::Serving {
        slot: store.value.slot(),
        owner: store.value.user_id,
    });
    Ok(Prepared {
        store,
        least: if transfer == Some(Cap::Import) {
            StoreRole::Editor
        } else {
            StoreRole::Viewer
        },
        presented: p,
        guards,
        transfer,
    })
}

/// The export's `store` parameter, read without consuming the query (the store layer
/// checks the rest).
fn export_store_param(query: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(query) = query else {
        return Ok(None);
    };
    let pairs: Vec<(String, String)> = query_pairs(query)?;
    let mut values = pairs
        .into_iter()
        .filter(|(k, _)| k == "store")
        .map(|(_, v)| v);
    match (values.next(), values.next()) {
        (v, None) => Ok(v),
        (_, Some(_)) => Err(ApiError::invalid_argument(
            "store",
            "the query parameter store may be given once",
        )),
    }
}

pub(crate) fn query_pairs(query: &str) -> Result<Vec<(String, String)>, ApiError> {
    let uri: http::Uri = format!("/?{query}")
        .parse()
        .map_err(|_| ApiError::invalid_argument("query", "the query string is malformed"))?;
    axum::extract::Query::<Vec<(String, String)>>::try_from_uri(&uri)
        .map(|q| q.0)
        .map_err(|_| ApiError::invalid_argument("query", "the query string is malformed"))
}

async fn run(edge: &EdgeState, mut request: Request, next: Next, prepared: Prepared) -> Response {
    let Prepared {
        store,
        least,
        presented,
        guards,
        transfer,
    } = prepared;
    let store_id = store.value.id;
    let recheck = {
        let edge = edge.clone();
        let p = presented.clone();
        move || -> BoxFuture<'static, bool> {
            let edge = edge.clone();
            let p = p.clone();
            Box::pin(async move { edge.recheck(&p, store_id, least).await.is_ok() })
        }
    };
    if transfer == Some(Cap::Import) {
        let body = std::mem::take(request.body_mut());
        *request.body_mut() = rechecked(body, recheck.clone(), RECHECK_EVERY);
    }
    let mut response = next.run(request).await;
    let now = edge.now();
    let streams = matches!(transfer, Some(Cap::Export | Cap::Events));
    if streams && response.status() == StatusCode::OK {
        if transfer == Some(Cap::Export) {
            let date = Timestamp::from_millis(now).utc_date().unwrap_or_default();
            let name = export_file_name(store.value.name.expose(), &date);
            if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
                response
                    .headers_mut()
                    .insert(header::CONTENT_DISPOSITION, value);
            }
        }
        // The caps stay taken while the body streams (an export or an event stream), and
        // the credential is checked again.
        let (parts, body) = response.into_parts();
        let body = rechecked(body, recheck, RECHECK_EVERY);
        let body = Body::from_stream(body.into_data_stream().map(move |frame| {
            let _held = &guards;
            frame
        }));
        return Response::from_parts(parts, body);
    }
    drop(guards);
    response
}

/// `body`, checked again every `every` by `check`; when a check fails the body ends with
/// an error, which closes the connection.
pub(crate) fn rechecked<F>(body: Body, check: F, every: Duration) -> Body
where
    F: Fn() -> BoxFuture<'static, bool> + Send + Sync + 'static,
{
    let check = Arc::new(check);
    let start = tokio::time::Instant::now() + every;
    let stream = futures_util::stream::unfold(
        (body.into_data_stream(), start, check, false),
        move |(mut inner, mut next, check, done)| async move {
            if done {
                return None;
            }
            loop {
                tokio::select! {
                    biased;
                    () = tokio::time::sleep_until(next) => {
                        if !check().await {
                            tracing::info!(kind = "recheck", "a transfer's credential no longer passes");
                            let e = axum::Error::new(std::io::Error::other("the credential no longer passes"));
                            return Some((Err(e), (inner, next, check, true)));
                        }
                        next += every;
                    }
                    item = inner.next() => {
                        return item.map(|i| (i, (inner, next, check, false)));
                    }
                }
            }
        },
    );
    Body::from_stream(stream)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use bytes::Bytes;

    use super::*;

    #[test]
    fn route_access() {
        assert_eq!(access(&Method::GET, "/healthz"), Access::Open);
        assert_eq!(access(&Method::POST, "/v1/local/session"), Access::Open);
        assert_eq!(access(&Method::GET, "/v1/session"), Access::Session);
        assert_eq!(access(&Method::DELETE, "/v1/account"), Access::WhileDeleted);
        assert_eq!(access(&Method::GET, "/v1/users/{id}/stores"), Access::Admin);
        assert_eq!(access(&Method::GET, "/v1/admin/status"), Access::Admin);
        assert_eq!(access(&Method::POST, "/v1/stores"), Access::Control);
    }

    #[test]
    fn authorization_forms() {
        let mut map = HeaderMap::new();
        map.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic abc"));
        assert!(Presented::headers(Arrival::Public, &map, None).malformed);
        map.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer abc"),
        );
        let p = Presented::headers(Arrival::Public, &map, None);
        assert_eq!(p.bearer.unwrap().expose(), "abc");
        for scheme in ["bearer", "BEARER", "bEaReR"] {
            let value = HeaderValue::from_str(&format!("{scheme} abc")).unwrap();
            map.insert(header::AUTHORIZATION, value);
            let p = Presented::headers(Arrival::Public, &map, None);
            assert_eq!(p.bearer.unwrap().expose(), "abc", "{scheme}");
        }
        map.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer "));
        assert!(Presented::headers(Arrival::Public, &map, None).malformed);
        map.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearerabc"));
        assert!(Presented::headers(Arrival::Public, &map, None).malformed);
        map.append(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer def"),
        );
        assert!(Presented::headers(Arrival::Public, &map, None).malformed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_transfer_ends_when_its_credential_stops_passing() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
        let body = Body::from_stream(tokio_stream_from(rx));
        let ok = Arc::new(AtomicBool::new(true));
        let flag = ok.clone();
        let body = rechecked(
            body,
            move || {
                let flag = flag.clone();
                Box::pin(async move { flag.load(Ordering::SeqCst) })
            },
            RECHECK_EVERY,
        );
        let mut body = body.into_data_stream();
        tx.send(Ok(Bytes::from_static(b"one"))).await.unwrap();
        assert_eq!(body.next().await.unwrap().unwrap(), "one");
        // A check that passes lets the transfer go on.
        tokio::time::advance(Duration::from_secs(61)).await;
        tx.send(Ok(Bytes::from_static(b"two"))).await.unwrap();
        assert_eq!(body.next().await.unwrap().unwrap(), "two");
        // A revoked credential ends it at the next check, within a minute.
        ok.store(false, Ordering::SeqCst);
        let next = body.next().await.unwrap();
        assert!(next.is_err());
        assert!(body.next().await.is_none());
    }

    #[tokio::test]
    async fn the_transfer_recheck_does_not_keep_a_local_session_alive() {
        use knoggin_state::testing::{TestClock, test_field_keys};
        use knoggin_state::{LocalFileDb, StateDb, Users};

        use crate::edge::{EdgeConfig, EdgeParts};
        use crate::local::LocalSessions;

        let clock = TestClock::new();
        let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
        let fields = Arc::new(test_field_keys());
        let users = Users::new(db.clone(), fields.clone());
        let user = crate::local::ensure_local_user(&users, clock.now())
            .await
            .unwrap();
        let personal = users
            .get(user)
            .await
            .unwrap()
            .unwrap()
            .value
            .personal_store_id;
        let local = Arc::new(LocalSessions::new("http://127.0.0.1:1".into()));
        let parts = EdgeParts {
            db,
            field_keys: fields,
            clock: clock.clock(),
            host: None,
            local: Some(local.clone()),
        };
        let config = EdgeConfig::local(Some("http://127.0.0.1:7690".into()), "0.1.0".into());
        let edge = EdgeState::new(config, parts).await.unwrap();
        let code = local.new_code(clock.now()).unwrap();
        let token = local.redeem(&code, clock.now()).unwrap().unwrap();
        let mut map = HeaderMap::new();
        map.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        let web = Arrival::Web {
            authority: "127.0.0.1:1".into(),
        };
        let p = Presented::headers(web, &map, None);
        clock.advance(23 * MILLIS_PER_DAY / 24);
        assert!(edge.recheck(&p, personal, StoreRole::Viewer).await.is_ok());
        clock.advance(2 * MILLIS_PER_DAY / 24);
        assert!(
            edge.recheck(&p, personal, StoreRole::Viewer).await.is_err(),
            "24 hours after the last request the session is idle, re-checks or not"
        );
    }

    /// The re-check of an open transfer (an event stream, an export, an import) runs the
    /// credential check again, so it fails once the API key is revoked, once its store is
    /// deleted, and once its user is removed.
    #[tokio::test]
    async fn the_transfer_recheck_fails_for_a_revoked_key_a_deleted_store_or_a_removed_user() {
        use knoggin_state::testing::{TestClock, test_field_keys};
        use knoggin_state::{ApiKeys, LocalFileDb, NewApiKey, StateDb, Stores, Users};

        use crate::edge::{EdgeConfig, EdgeParts};

        let clock = TestClock::new();
        let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
        let fields = Arc::new(test_field_keys());
        let users = Users::new(db.clone(), fields.clone());
        let stores = Stores::new(db.clone(), fields.clone());
        let api_keys = ApiKeys::new(db.clone(), fields.clone());
        let user = crate::local::ensure_local_user(&users, clock.now())
            .await
            .unwrap();
        let personal = users
            .get(user)
            .await
            .unwrap()
            .unwrap()
            .value
            .personal_store_id;
        let parts = EdgeParts {
            db,
            field_keys: fields,
            clock: clock.clock(),
            host: None,
            local: None,
        };
        let config = EdgeConfig::local(Some("http://127.0.0.1:7690".into()), "0.1.0".into());
        let edge = EdgeState::new(config, parts).await.unwrap();
        let new_key = || async {
            let (secret, hash, prefix) = knoggin_crypto::token::new_api_key().unwrap();
            let new = NewApiKey {
                id: Uuid::now_v7(),
                hash,
                prefix,
                key_expires_ms: clock.now() + 90 * MILLIS_PER_DAY,
            };
            let key = api_keys
                .create(
                    user,
                    user,
                    personal,
                    new,
                    Sensitive::new("k".into()),
                    vec![Permission::Read],
                    clock.now(),
                )
                .await
                .unwrap();
            let mut map = HeaderMap::new();
            map.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {secret}")).unwrap(),
            );
            (key.id, map)
        };
        let fixed = Arrival::Fixed { port: 7690 };

        let (id, map) = new_key().await;
        let p = Presented::headers(fixed.clone(), &map, None);
        assert!(edge.recheck(&p, personal, StoreRole::Viewer).await.is_ok());
        api_keys.revoke(personal, id, clock.now()).await.unwrap();
        assert!(
            edge.recheck(&p, personal, StoreRole::Viewer).await.is_err(),
            "revoked"
        );

        let (_, map) = new_key().await;
        let p = Presented::headers(fixed.clone(), &map, None);
        let mark = |at: Option<i64>| {
            stores.update(user, personal, move |s: &mut StoreRecord| {
                s.deleted_at_ms = at;
                Ok::<_, StateError>(())
            })
        };
        mark(Some(clock.now())).await.unwrap();
        assert!(
            edge.recheck(&p, personal, StoreRole::Viewer).await.is_err(),
            "store deleted"
        );
        mark(None).await.unwrap();
        assert!(
            edge.recheck(&p, personal, StoreRole::Viewer).await.is_ok(),
            "store back"
        );
        users
            .update(user, |u: &mut User| {
                u.deleted_at_ms = Some(clock.now());
                u.deleted_by = Some(DeletedBy::Admin);
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
        assert!(
            edge.recheck(&p, personal, StoreRole::Viewer).await.is_err(),
            "user removed"
        );
    }

    /// An event stream through the whole edge, with a stub in place of the store layer:
    /// it ends within a minute of the session ending (a logout).
    #[tokio::test(start_paused = true)]
    async fn an_event_stream_ends_when_its_session_ends() {
        use knoggin_state::testing::{TestClock, test_field_keys};
        use knoggin_state::{LocalFileDb, StateDb, Users};
        use tower::ServiceExt;

        use crate::edge::{EdgeConfig, EdgeParts};
        use crate::local::LocalSessions;

        let clock = TestClock::new();
        let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
        let fields = Arc::new(test_field_keys());
        let users = Users::new(db.clone(), fields.clone());
        crate::local::ensure_local_user(&users, clock.now())
            .await
            .unwrap();
        let local = Arc::new(LocalSessions::new("http://127.0.0.1:1".into()));
        let parts = EdgeParts {
            db,
            field_keys: fields,
            clock: clock.clock(),
            host: None,
            local: Some(local.clone()),
        };
        let config = EdgeConfig::local(Some("http://127.0.0.1:7690".into()), "0.1.0".into());
        let edge = EdgeState::new(config, parts).await.unwrap();
        // The stub stream sends one frame, then stays open.
        let stub = axum::Router::new().route(
            "/v1/ui/events",
            axum::routing::get(|| async {
                let first = futures_util::stream::once(async {
                    Ok::<_, std::io::Error>(Bytes::from_static(b": hello\n\n"))
                });
                Body::from_stream(first.chain(futures_util::stream::pending()))
            }),
        );
        let app = crate::edge::edge_layer(edge, stub, axum::Router::new());
        let code = local.new_code(clock.now()).unwrap();
        let token = local.redeem(&code, clock.now()).unwrap().unwrap();
        let request = || {
            let mut r = Request::builder()
                .uri("/v1/ui/events")
                .header("host", "127.0.0.1:1")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            r.extensions_mut().insert(Arrival::Web {
                authority: "127.0.0.1:1".into(),
            });
            r
        };
        let mut streams = Vec::new();
        for _ in 0..10 {
            let r = app.clone().oneshot(request()).await.unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            streams.push(r.into_body().into_data_stream());
        }
        let refused = app.clone().oneshot(request()).await.unwrap();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        let mut body = streams.pop().unwrap();
        assert_eq!(body.next().await.unwrap().unwrap(), ": hello\n\n");
        // A check that passes keeps the stream open.
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(
            tokio::time::timeout(Duration::from_secs(1), body.next())
                .await
                .is_err()
        );
        local.forget_all_but(None);
        let next = body.next().await.unwrap();
        assert!(next.is_err(), "the stream ends at the next check");
        assert!(body.next().await.is_none());
    }

    fn tokio_stream_from(
        rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
    ) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
        futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|i| (i, rx)) })
    }
}
