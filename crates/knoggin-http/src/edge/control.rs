// SPDX-License-Identifier: AGPL-3.0-only
//! The control routes that are the same code in both modes: health, the session, stores,
//! API keys, the account and the admin's users. The credential check ran before every one
//! of them and left a [`Caller`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use knoggin_core::ops::{Items, Page};
use knoggin_core::time::Timestamp;
use knoggin_core::{Sensitive, StoreId, UserId};
use knoggin_crypto::token::new_api_key;
use knoggin_state::record::{
    Account, ApiKey, AppAction, DeletedBy, KeeperId, LeaseState, Member, MemberRole, ParkReason,
    Permission, Slot, StoreKind, StoreRecord, User,
};
use knoggin_state::removal::{self, request_park, serving_slots};
use knoggin_state::snapshots::{SnapshotScope, SnapshotScopes};
use knoggin_state::stores::MAX_APP_NAME_CHARS;
use knoggin_state::users::{LOCAL_IDENTITY, Users};
use knoggin_state::{NewApiKey, NewStore, StateError, Versioned};
use serde::Serialize;
use uuid::Uuid;

use super::access::StoreRole;
use super::check::{Caller, Credential, SessionSeen, state_error};
use super::members::audit;
use super::shapes::{
    AccountDeleted, ContainerView, CreateKey, CreateStore, CreatedKey, DeleteAccount, Health,
    KeyView, OwnerView, Provider, QuotaView, Ready, RotateKey, SessionApp, SessionCredential,
    SessionUser, SessionView, SharedAppRemoval, StoreView, UpdateStore, UserView, delete_after,
};
use super::{Arrival, EdgeState, Role};
use crate::error::{ApiError, Code};
use crate::store_api::extract::{JsonBody, QueryMap};

pub(super) type Answer = Result<Response, ApiError>;
type Edge = State<EdgeState>;

/// What the session object says of an API key's app: the app (`Some(None)` for a
/// personal store, `None` for any other credential), and whether the key's maker left it.
pub(crate) type KeyApp = (Option<Option<SessionApp>>, bool);

/// The routes, over `edge`.
pub(crate) fn routes(edge: EdgeState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/v1/session", get(session))
        .route("/v1/openapi.json", get(openapi))
        .route("/v1/stores", get(list_stores).post(create_store))
        .route(
            "/v1/stores/{id}",
            get(get_store).patch(update_store).delete(delete_store),
        )
        .route("/v1/stores/{id}/undelete", post(undelete_store))
        .route("/v1/stores/{id}/keys", get(list_keys).post(create_key))
        .route("/v1/stores/{id}/keys/{keyId}/rotate", post(rotate_key))
        .route(
            "/v1/stores/{id}/keys/{keyId}",
            axum::routing::delete(revoke_key),
        )
        .route("/v1/account", axum::routing::delete(delete_account))
        .route("/v1/account/removal-preview", get(account_removal_preview))
        .route("/v1/account/undelete", post(undelete_account))
        .route("/v1/users", get(list_users))
        .route("/v1/users/{id}", axum::routing::delete(remove_user))
        .route("/v1/users/{id}/stores", get(user_stores))
        .route("/v1/users/{id}/removal-preview", get(user_removal_preview))
        .route("/v1/users/{id}/undelete", post(restore_user))
        .with_state(edge)
}

pub(super) fn json<T: Serialize>(status: StatusCode, value: &T) -> Answer {
    let body = serde_json::to_vec(value).map_err(|_| ApiError::internal())?;
    let mut r = (status, body).into_response();
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Ok(r)
}

pub(super) fn ok<T: Serialize>(value: &T) -> Answer {
    json(StatusCode::OK, value)
}

const ALREADY_EXISTS: &str = "An app with this name already exists.";

/// A store or key name: 1 to 64 characters after trimming, no control characters.
fn checked_name(field: &str, name: &str) -> Result<String, ApiError> {
    let name = name.trim();
    let count = name.chars().count();
    if count == 0 || count > MAX_APP_NAME_CHARS {
        return Err(ApiError::invalid_argument(
            field,
            format!("{field} must be 1 to {MAX_APP_NAME_CHARS} characters"),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(ApiError::invalid_argument(
            field,
            format!("{field} may not hold control characters"),
        ));
    }
    Ok(name.to_owned())
}

pub(super) fn path_id(text: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(text).map_err(|_| ApiError::invalid_argument("id", "the ID must be a UUID"))
}

/// On a local install, keys, store deletion and data deletion belong to the owner of the
/// machine: a cookie session from the public address may not do them, so that an
/// identity later taken off the allow-list leaves no key behind.
fn owner_only(edge: &EdgeState, c: &Caller) -> Result<(), ApiError> {
    if edge.inner().config.role == Role::Local && matches!(c.credential, Credential::Cookie(..)) {
        return Err(ApiError::permission_denied(
            "Keys are managed on the machine that runs Knoggin. Run knoggin open there.",
        ));
    }
    Ok(())
}

fn not_found_store() -> ApiError {
    ApiError::not_found("No such store")
}

/// A store ID from the path.
pub(super) fn store_id(text: &str) -> Result<StoreId, ApiError> {
    path_id(text).map(StoreId::from_uuid)
}

impl EdgeState {
    /// Memory counts of the stores open in this process.
    fn live_counts(&self) -> HashMap<StoreId, u64> {
        self.inner()
            .host
            .as_ref()
            .map(|h| {
                h.report()
                    .stores
                    .into_iter()
                    .map(|s| (s.store_id, s.memory_count))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn store_view(&self, r: &StoreRecord, role: StoreRole) -> StoreView {
        let live = self.live_counts().get(&r.id).copied();
        let c = &self.inner().config;
        StoreView::new(
            r,
            role,
            c.soft_delete_days,
            live,
            c.stored_bytes_per_shared_app,
        )
    }

    /// An account's allowance and usage, from the store records; `None` without a cap.
    async fn quota(&self, account: Account) -> Result<Option<QuotaView>, ApiError> {
        let c = &self.inner().config;
        let limit = match account {
            Account::Owner(_) => c.stored_bytes_per_user,
            Account::SharedApp(_) => c.stored_bytes_per_shared_app,
        };
        let Some(limit) = limit else {
            return Ok(None);
        };
        let used = self
            .inner()
            .stores
            .used(account)
            .await
            .map_err(state_error)?;
        Ok(Some(QuotaView {
            limit_bytes: limit,
            used_bytes: used,
        }))
    }

    /// The account of the session's caller: an API key's store's, else the user's own.
    async fn caller_account(&self, seen: &SessionSeen) -> Result<Option<Account>, ApiError> {
        let SessionSeen::Caller(caller) = seen else {
            return Ok(None);
        };
        let user = caller.user.value.id;
        if let Credential::ApiKey(k, _) = &caller.credential {
            let store = self
                .inner()
                .stores
                .get_of(user, k.value.store_id)
                .await
                .map_err(state_error)?;
            return Ok(store.map(|s| s.value.account()));
        }
        Ok(Some(Account::Owner(user)))
    }

    /// A store marked deleted is dropped from memory at once, without a save.
    fn drop_open(&self, store: StoreId) {
        if let Some(host) = &self.inner().host {
            host.drop_store(store);
        }
    }

    pub(crate) fn undo_window_passed(&self, at_ms: i64) -> bool {
        delete_after(at_ms, self.inner().config.soft_delete_days).millis() <= self.now()
    }

    /// Removes `user` (see `knoggin_state::removal::remove_user`), then on a local install
    /// drops their open stores at once, without a save. `keep` is the cookie session that
    /// asked for its own account's deletion, which stays valid so that the owner can undo.
    pub async fn mark_user_deleted(
        &self,
        user: UserId,
        by: DeletedBy,
        keep: Option<&[u8; 32]>,
    ) -> Result<i64, ApiError> {
        let inner = self.inner();
        let removed = removal::remove_user(&inner.removal, user, by, keep, self.now()).await;
        if inner.host.is_some() {
            for store in inner.stores.list(user).await.map_err(state_error)? {
                if store.value.deleted_at_ms.is_some() {
                    self.drop_open(store.value.id);
                }
            }
        }
        removed.map_err(state_error)
    }

    /// Clears the user's mark and brings back the stores deleted with it.
    async fn unmark_user(&self, user: &Versioned<User>) -> Result<Versioned<User>, ApiError> {
        let inner = self.inner();
        let at = user.value.deleted_at_ms.ok_or_else(|| {
            ApiError::new(Code::Conflict, "The account is not scheduled for deletion")
        })?;
        if self.undo_window_passed(at) {
            return Err(ApiError::new(Code::Conflict, "The undo period has passed"));
        }
        let now = self.now();
        let by = user.value.deleted_by.unwrap_or(DeletedBy::Admin);
        removal::drop_memberships(&inner.removal, user, by, now)
            .await
            .map_err(state_error)?;
        // Before the mark is cleared. A removal by an admin or the provider ends the person's
        // personal keys for good. Shared app keys belong to the app during repair and undo.
        if user.value.deleted_by == Some(DeletedBy::Admin) {
            for store in inner
                .stores
                .list(user.value.id)
                .await
                .map_err(state_error)?
            {
                if store.value.shared {
                    continue;
                }
                inner
                    .api_keys
                    .revoke_all(store.value.id, now)
                    .await
                    .map_err(state_error)?;
            }
        }
        // Only the mark decided on above is cleared. A removal that landed since `user` was
        // read (an admin's, the command's or the provider's) may need the keys revoked, so
        // this undo writes nothing; asked again, it decides from a fresh read.
        let after = inner.users.clear_removal(user).await.map_err(|e| match e {
            StateError::Conflict => {
                ApiError::new(Code::Conflict, "The account changed meanwhile; try again")
            }
            e => state_error(e),
        })?;
        for store in inner
            .stores
            .list(user.value.id)
            .await
            .map_err(state_error)?
        {
            if store.value.deleted_at_ms == Some(at) {
                inner
                    .stores
                    .update(user.value.id, store.value.id, |s| {
                        if s.deleted_at_ms == Some(at) {
                            s.deleted_at_ms = None;
                        }
                        Ok::<_, StateError>(())
                    })
                    .await
                    .map_err(state_error)?;
            }
        }
        Ok(after)
    }

    /// The app of an API key's store, for the session object: `Some(None)` for a personal
    /// store, `None` for any other credential; with whether the key's maker left the app
    /// ([`Self::maker_left`]).
    pub(crate) async fn key_app(&self, seen: &SessionSeen) -> Result<KeyApp, ApiError> {
        let SessionSeen::Caller(caller) = seen else {
            return Ok((None, false));
        };
        let Credential::ApiKey(k, _) = &caller.credential else {
            return Ok((None, false));
        };
        let Some(store) = self
            .inner()
            .stores
            .get_of(caller.user.value.id, k.value.store_id)
            .await
            .map_err(state_error)?
        else {
            return Ok((Some(None), false));
        };
        let left = self.maker_left(&store.value).await?(k.value.created_by);
        let app = match store.value.kind {
            StoreKind::App => Some(SessionApp {
                name: store.value.name.expose().clone(),
                shared: store.value.shared,
            }),
            StoreKind::Personal => None,
        };
        Ok((Some(app), left))
    }

    /// Whether the maker of a key of `store` can no longer manage its keys: the app is
    /// shared, and they are neither its owner nor an app admin (removed, taken out of the
    /// app, or moved to editor or viewer). Worked out from the people now; nothing is
    /// stored.
    pub(crate) async fn maker_left(
        &self,
        store: &StoreRecord,
    ) -> Result<impl Fn(UserId) -> bool + use<>, ApiError> {
        let managers = if store.shared {
            let inner = self.inner();
            let mut admins = Vec::new();
            for admin in inner
                .members
                .list(store.id)
                .await
                .map_err(state_error)?
                .into_iter()
                .filter(|m| m.value.role == MemberRole::Admin)
                .map(|m| m.value.user_id)
                .chain(std::iter::once(store.user_id))
            {
                if inner
                    .users
                    .get(admin)
                    .await
                    .map_err(state_error)?
                    .is_some_and(|u| {
                        u.value.deleted_at_ms.is_none() && self.allowed_on_server(&u.value)
                    })
                {
                    admins.push(admin);
                }
            }
            Some(admins)
        } else {
            None
        };
        Ok(move |maker: UserId| managers.as_ref().is_some_and(|m| !m.contains(&maker)))
    }

    /// The session object for what the credential check saw. `app` comes from
    /// [`Self::key_app`].
    pub(crate) fn session_view(
        &self,
        seen: &SessionSeen,
        web_sign_in: bool,
        (app, left): KeyApp,
    ) -> SessionView {
        let c = &self.inner().config;
        let public = c.public_url.clone().or_else(|| c.own_url.clone());
        let mut view = SessionView {
            mode: match c.role {
                Role::Local => "local",
                Role::Server => "server",
            },
            auth: c.auth_mode.as_str(),
            version: c.version.clone(),
            source_url: c.source_url.clone(),
            docs_url: format!("{}/blob/v{}/docs", c.source_url, c.version),
            mcp_url: public.as_ref().map(|p| format!("{p}/mcp")),
            public_url: public,
            signed_in: false,
            signed_out_reason: None,
            provider: self.inner().oauth.as_ref().map(|o| Provider {
                name: o.config.provider_name.clone(),
            }),
            user: None,
            credential: None,
            personal_store_id: None,
            soft_delete_days: c.soft_delete_days,
            retention_days: c.retention_days,
            key_max_days: c.key_max_days,
            idle_seconds: c.idle_seconds,
            web_sign_in,
            quota: None,
        };
        match seen {
            SessionSeen::Nobody => {}
            SessionSeen::SignedOut(reason) => view.signed_out_reason = Some(reason),
            SessionSeen::Caller(caller) => {
                let u = &caller.user.value;
                view.signed_in = true;
                let (kind, permissions, store_id) = match &caller.credential {
                    Credential::ApiKey(k, _) => (
                        "api_key",
                        k.value.permissions.iter().map(|p| p.as_str()).collect(),
                        Some(k.value.store_id),
                    ),
                    Credential::Local => ("local", vec!["memory:read", "memory:write"], None),
                    Credential::LocalSession(_) | Credential::Cookie(..) => {
                        ("session", vec!["memory:read", "memory:write"], None)
                    }
                    Credential::Oauth(_) => ("oauth", vec!["memory:read", "memory:write"], None),
                    Credential::None => ("none", vec!["memory:read", "memory:write"], None),
                };
                let expires_at = match &caller.credential {
                    Credential::ApiKey(k, _) => {
                        Some(Timestamp::from_millis(k.value.key_expires_ms))
                    }
                    _ => None,
                };
                let maker_left = expires_at.map(|_| left);
                view.credential = Some(SessionCredential {
                    kind,
                    permissions,
                    store_id,
                    expires_at,
                    app,
                    maker_left,
                });
                view.user = Some(if store_id.is_some() {
                    SessionUser {
                        id: u.id,
                        name: None,
                        email: None,
                        is_admin: None,
                        deleted_at: None,
                        delete_after: None,
                    }
                } else {
                    view.personal_store_id = Some(u.personal_store_id);
                    // The one local user has no name and no email: a cookie session there
                    // reports those of the identity that signed in.
                    let (name, email) = match (&caller.credential, u.issuer == LOCAL_IDENTITY) {
                        (Credential::Cookie(_, s), true) => (&s.value.name, &s.value.email),
                        (_, true) => (&None, &None),
                        (_, false) => (&u.name, &u.email),
                    };
                    SessionUser {
                        id: u.id,
                        name: Some(name.as_ref().map(|n| n.expose().clone())),
                        email: Some(email.as_ref().map(|e| e.expose().clone())),
                        is_admin: Some(caller.is_admin),
                        deleted_at: Some(u.deleted_at_ms.map(Timestamp::from_millis)),
                        delete_after: Some(
                            u.deleted_at_ms.map(|t| delete_after(t, c.soft_delete_days)),
                        ),
                    }
                });
            }
        }
        view
    }
}

#[utoipa::path(get, path = "/healthz", tag = "status",
    responses((status = 200, body = Health)))]
pub(crate) async fn healthz(State(edge): Edge) -> Answer {
    ok(&Health {
        status: "ok",
        version: edge.inner().config.version.clone(),
    })
}

#[utoipa::path(get, path = "/readyz", tag = "status",
    responses((status = 200, body = Ready), (status = 503, body = Ready)))]
pub(crate) async fn readyz(State(edge): Edge) -> Answer {
    if edge
        .inner()
        .ready
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        ok(&Ready { status: "ready" })
    } else {
        json(
            StatusCode::SERVICE_UNAVAILABLE,
            &Ready { status: "starting" },
        )
    }
}

#[utoipa::path(get, path = "/v1/session", tag = "session",
    responses((status = 200, body = SessionView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn session(
    State(edge): Edge,
    Extension(seen): Extension<SessionSeen>,
    Extension(arrival): Extension<Arrival>,
    headers: HeaderMap,
) -> Answer {
    let app = edge.key_app(&seen).await?;
    let mut view = edge.session_view(&seen, edge.web_sign_in(&arrival, &headers), app);
    if let Some(account) = edge.caller_account(&seen).await? {
        view.quota = edge.quota(account).await?;
    }
    ok(&view)
}

#[utoipa::path(get, path = "/v1/openapi.json", tag = "session",
    responses((status = 200, description = "The OpenAPI 3.1 document of `/v1`")))]
pub(crate) async fn openapi() -> Answer {
    let mut r = super::openapi::document_json().into_response();
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Ok(r)
}

fn note_store_owner(view: &mut StoreView, store: &StoreRecord, owner: &User) {
    view.owner.name = Some(owner.name.as_ref().map(|name| name.expose().clone()));
    // Account removal stamps the app with the owner's mark, leaving earlier app deletions alone.
    if store.shared && store.deleted_at_ms.is_some() && store.deleted_at_ms == owner.deleted_at_ms {
        view.deleted_with_owner = Some(true);
    }
}

fn note_direct_add(view: &mut StoreView, member: &Member) {
    if let Some(adder) = member.added_by {
        view.added_by = Some(adder);
        view.added_at = Some(Timestamp::from_millis(member.joined_ms));
    }
}

#[utoipa::path(get, path = "/v1/stores", tag = "stores",
    params(("includeDeleted" = Option<bool>, Query, description = "Default true")),
    responses((status = 200, body = Items<StoreView>), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn list_stores(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    mut q: QueryMap,
) -> Answer {
    let include_deleted = q.flag("includeDeleted", true)?;
    q.finish()?;
    let inner = edge.inner();
    let user = c.user.value.id;
    let mut stores: Vec<(StoreRecord, StoreRole, Option<Member>)> = inner
        .stores
        .list(user)
        .await
        .map_err(state_error)?
        .into_iter()
        .map(|s| (s.value, StoreRole::Owner, None))
        .collect();
    // The apps others share with the caller: a membership counts while the app is shared.
    for m in inner.members.apps_of(user).await.map_err(state_error)? {
        if let Some(s) = inner
            .stores
            .get(m.value.store_id)
            .await
            .map_err(state_error)?
            .filter(|s| s.value.shared)
        {
            stores.push((s.value, m.value.role.into(), Some(m.value)));
        }
    }
    stores.retain(|(s, _, _)| include_deleted || s.deleted_at_ms.is_none());
    stores.sort_by_cached_key(|(s, _, _)| {
        (
            s.kind != StoreKind::Personal,
            s.name.expose().to_lowercase(),
        )
    });
    let live = edge.live_counts();
    let config = &inner.config;
    let mut items = Vec::with_capacity(stores.len());
    let mut people = HashMap::new();
    for (s, role, member) in &stores {
        let mut view = StoreView::new(
            s,
            *role,
            config.soft_delete_days,
            live.get(&s.id).copied(),
            config.stored_bytes_per_shared_app,
        );
        if let Some(m) = member {
            note_direct_add(&mut view, m);
        }
        if s.shared {
            for person in std::iter::once(s.user_id).chain(view.added_by) {
                if let std::collections::hash_map::Entry::Vacant(entry) = people.entry(person) {
                    let user = inner
                        .users
                        .get(person)
                        .await
                        .map_err(state_error)?
                        .map(|u| u.value);
                    entry.insert(user);
                }
            }
            if let Some(owner) = people.get(&s.user_id).and_then(Option::as_ref) {
                note_store_owner(&mut view, s, owner);
            }
            view.added_by_name = view
                .added_by
                .and_then(|id| people.get(&id)?.as_ref()?.name.as_ref())
                .map(|name| name.expose().clone());
        }
        items.push(view);
    }
    ok(&Items { items })
}

#[utoipa::path(post, path = "/v1/stores", tag = "stores", request_body = CreateStore,
    responses((status = 201, body = StoreView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn create_store(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    q: QueryMap,
    JsonBody(body): JsonBody<CreateStore>,
) -> Answer {
    q.finish()?;
    let name = checked_name("name", &body.name)?;
    let isolated = body.isolated.unwrap_or(false);
    if isolated {
        edge.may_isolate()?;
    }
    let store = NewStore {
        id: StoreId::from_uuid(Uuid::now_v7()),
        name: Sensitive::new(name),
    };
    // One write: an app that exists is never without the setting it was made with.
    match edge
        .inner()
        .stores
        .create_app_isolated(c.user.value.id, store, isolated, edge.now())
        .await
    {
        Ok(r) => json(
            StatusCode::CREATED,
            &edge.store_view(&r.value, StoreRole::Owner),
        ),
        Err(StateError::AlreadyExists) => Err(ApiError::new(Code::AlreadyExists, ALREADY_EXISTS)),
        Err(StateError::LimitReached) => Err(ApiError::new(
            Code::Conflict,
            "A user has at most 1,000 apps",
        )),
        Err(e) => Err(state_error(e)),
    }
}

#[utoipa::path(get, path = "/v1/stores/{id}", tag = "stores",
    responses((status = 200, body = StoreView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn get_store(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let (store, role) = edge
        .store_access(&c, store_id(&id)?, StoreRole::Viewer)
        .await?;
    let store = store.value;
    let inner = edge.inner();
    let mut view = edge.store_view(&store, role);
    let owner = inner.users.get(store.user_id).await.map_err(state_error)?;
    view.owner.name = Some(None);
    if let Some(owner) = &owner {
        note_store_owner(&mut view, &store, &owner.value);
    }
    if let Some(m) = inner
        .members
        .get(store.id, c.user.value.id)
        .await
        .map_err(state_error)?
        .filter(|_| role != StoreRole::Owner)
    {
        note_direct_add(&mut view, &m.value);
    }
    if store.shared {
        let members = inner.members.list(store.id).await.map_err(state_error)?;
        view.people = Some(members.len() as u64 + 1);
        view.keys_stopped = owner.as_ref().map(|u| !edge.allowed_on_server(&u.value));
        if role == StoreRole::Owner && view.delete_after.is_none() && members.is_empty() {
            view.unsharing_exceeds_quota = edge
                .quota(Account::Owner(store.user_id))
                .await?
                .map(|q| q.used_bytes.saturating_add(store.used_bytes()) > q.limit_bytes);
        }
    } else if store.kind == StoreKind::App && role == StoreRole::Owner {
        view.shared_app_limit = inner.config.stored_bytes_per_shared_app;
    }
    ok(&view)
}

#[utoipa::path(patch, path = "/v1/stores/{id}", tag = "stores", request_body = UpdateStore,
    responses((status = 200, body = StoreView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn update_store(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
    JsonBody(body): JsonBody<UpdateStore>,
) -> Answer {
    q.finish()?;
    if body.isolated.is_some() && body.shared.is_some() {
        return Err(ApiError::invalid_argument(
            "shared",
            "Change isolated and shared one at a time",
        ));
    }
    if body.shared.is_some() {
        edge.may_share()?;
    }
    // Where the app runs, and who else may use it, are the owner's choice.
    let least = if body.isolated.is_some() || body.shared.is_some() {
        StoreRole::Owner
    } else {
        StoreRole::Admin
    };
    let (store, role) = edge.store_access(&c, store_id(&id)?, least).await?;
    let name = body
        .name
        .as_deref()
        .map(|n| checked_name("name", n))
        .transpose()?;
    if let Some(isolated) = body.isolated {
        isolation_change(&store.value)?;
        if isolated {
            edge.may_isolate()?;
        }
    }
    if name.is_none() && body.isolated.is_none() && body.shared.is_none() {
        return ok(&edge.store_view(&store.value, role));
    }
    // The name and the setting go in one write, so a refusal changes neither.
    let set = |s: &mut StoreRecord| -> Result<bool, ApiError> {
        let slot = s.slot();
        if let Some(isolated) = body.isolated {
            isolation_change(s)?;
            s.isolated = isolated;
        }
        if let Some(shared) = body.shared {
            if s.deleted_at_ms.is_some() {
                return Err(ApiError::store_deleting());
            }
            s.shared = shared;
        }
        Ok(s.slot() != slot)
    };
    let noted = Mutex::new(Vec::new());
    let (user, stores) = (store.value.user_id, &edge.inner().stores);
    // Sharing checks depend on the store and its owner. An add changes the store version,
    // and a competing ownership change bumps the owner's version. After a conflict, check
    // sharing again before attempting another write.
    let mut checked = store;
    for _ in 0..5 {
        let owner_write = if body
            .shared
            .is_some_and(|shared| shared != checked.value.shared)
        {
            let owner = edge
                .inner()
                .users
                .get(user)
                .await
                .map_err(state_error)?
                .ok_or_else(not_found_store)?;
            Some(Users::shared_apps_changed(&owner).map_err(state_error)?)
        } else {
            None
        };
        if let Some(shared) = body.shared {
            edge.sharing_change(&checked.value, shared).await?;
        }
        let settled = if body.shared == Some(true) && !checked.value.shared {
            edge.settle_private_sets(&checked.value).await?
        } else {
            None
        };
        let apply = |s: &mut StoreRecord| {
            let moved = set(s)?;
            if let Some(settled) = &settled {
                s.marks.clone_from(&settled.marks);
                s.kept_bytes = settled.kept_bytes;
            }
            s.drop_expired_set_keepers(edge.now());
            Ok(moved)
        };
        let attempted = AtomicBool::new(false);
        let recheck = AtomicBool::new(false);
        let noting = edge.noting(&c, &noted);
        let extra = |old: &Versioned<StoreRecord>, new: &StoreRecord| {
            // The state helper calls `extra` again after a write conflict. Return to
            // the outer loop so the next attempt reads the owner before recounting.
            if body.shared.is_some()
                && (old.version != checked.version || attempted.swap(true, Ordering::Relaxed))
            {
                recheck.store(true, Ordering::Relaxed);
                return Err(StateError::Conflict);
            }
            let mut writes = noting(old, new)?;
            writes.extend(owner_write.clone());
            Ok(writes)
        };
        let id = checked.value.id;
        let done = match name.clone() {
            Some(name) => stores
                .rename_with(
                    user,
                    id,
                    Sensitive::new(name),
                    |s| apply(s).map_err(Renaming),
                    extra,
                )
                .await
                .map_err(|r| r.0),
            None => stores
                .update_with(user, id, |s| apply(s).map_err(Refused), extra)
                .await
                .map_err(|r| r.0),
        };
        if !recheck.load(Ordering::Relaxed) {
            let (moved, after) = done?;
            for event in std::mem::take(&mut *noted.lock().unwrap_or_else(PoisonError::into_inner))
            {
                audit(after.value.id, &event);
            }
            if moved {
                edge.ask_old_holder_to_park(&after.value).await;
            }
            return ok(&edge.store_view(&after.value, role));
        }
        checked = stores
            .get_of(user, id)
            .await
            .map_err(state_error)?
            .ok_or_else(not_found_store)?;
    }
    Err(ApiError::unavailable(2))
}

impl EdgeState {
    async fn settle_private_sets(
        &self,
        current: &StoreRecord,
    ) -> Result<Option<StoreRecord>, ApiError> {
        let mut candidate = current.clone();
        let now = self.now();
        candidate.drop_expired_set_keepers(now);
        if !candidate
            .marks
            .iter()
            .flat_map(|m| &m.keepers)
            .any(|k| matches!(k.by, KeeperId::Set(_)))
        {
            return Ok(None);
        }
        let inner = self.inner();
        let server = SnapshotScopes::new(inner.db.clone(), inner.fields.clone())
            .sets(SnapshotScope::Server)
            .await
            .map_err(state_error)?;
        let mut recount = false;
        candidate.marks.retain_mut(|mark| {
            let counts = mark.counts_at(now);
            let before = mark.keepers.len();
            mark.keepers.retain(|k| match k.by {
                KeeperId::Set(id) => server.iter().any(|set| set.value.id == id),
                _ => true,
            });
            if counts && !mark.counts_at(now) {
                recount = true;
                mark.owner_charge_id = None;
            }
            mark.keepers.len() == before
                || !mark.keepers.is_empty()
                || mark.delete_due_ms.is_some()
                || mark.keep_until_ms.is_some_and(|until| until > now)
        });
        if recount {
            let files = if candidate.marks.iter().any(|mark| mark.counts_at(now)) {
                let place = self.place().map_err(|_| ApiError::unavailable(2))?;
                place
                    .files(current.id)
                    .await
                    .map_err(|_| ApiError::unavailable(2))?
            } else {
                Vec::new()
            };
            candidate
                .recount_kept(&files, now)
                .ok_or_else(|| ApiError::unavailable(2))?;
        }
        Ok(Some(candidate))
    }

    /// Whether the owner may turn sharing of `store` on or off: only for an app; on, while
    /// they own fewer shared apps than `limits.shared_apps_per_user` (one marked deleted is
    /// still theirs until it is erased, and its undo needs no room); off, once nobody else
    /// is in it.
    async fn sharing_change(&self, store: &StoreRecord, shared: bool) -> Result<(), ApiError> {
        if store.kind == StoreKind::Personal {
            return Err(ApiError::invalid_argument(
                "shared",
                "The personal store cannot be shared",
            ));
        }
        if store.shared == shared {
            return Ok(());
        }
        let inner = self.inner();
        if shared {
            let limit = inner.config.shared_apps_per_user;
            let owned = inner
                .stores
                .list(store.user_id)
                .await
                .map_err(state_error)?
                .iter()
                .filter(|s| s.value.shared)
                .count();
            if owned >= limit as usize {
                return Err(ApiError::new(
                    Code::ResourceExhausted,
                    format!(
                        "You already own {limit} shared {}.",
                        if limit == 1 { "app" } else { "apps" }
                    ),
                )
                .with_reason("shared_app_limit"));
            }
        } else if !inner
            .members
            .list(store.id)
            .await
            .map_err(state_error)?
            .is_empty()
        {
            return Err(ApiError::new(Code::Conflict, "Remove everyone first."));
        }
        Ok(())
    }
}

/// A refusal of a rename: a name another app has, and a store that is gone, have answers
/// of their own.
struct Renaming(ApiError);

impl From<StateError> for Renaming {
    fn from(e: StateError) -> Self {
        Self(match e {
            StateError::NotFound => not_found_store(),
            StateError::AlreadyExists => ApiError::new(Code::AlreadyExists, ALREADY_EXISTS),
            e => state_error(e),
        })
    }
}

/// Whether a store's `isolated` setting may change at all: never for the personal store,
/// never for a shared app.
fn isolation_change(r: &StoreRecord) -> Result<(), ApiError> {
    if r.kind == StoreKind::Personal {
        return Err(ApiError::invalid_argument(
            "isolated",
            "The personal store cannot be isolated",
        ));
    }
    if r.shared {
        return Err(ApiError::new(
            Code::Conflict,
            "A shared app always has its own container.",
        ));
    }
    Ok(())
}

impl EdgeState {
    /// An app can be isolated on a server only.
    fn may_isolate(&self) -> Result<(), ApiError> {
        if self.inner().config.role == Role::Local {
            return Err(ApiError::invalid_argument(
                "isolated",
                "Isolated apps need a Knoggin server. On this machine, run the agent under \
                 another OS account (see Apps and keys).",
            ));
        }
        Ok(())
    }

    /// After `isolated` changed and moved `store` to another slot: best effort, the
    /// container that last opened it is asked to park (`moved`) if its lease is not parked
    /// and still has the holder's generation; the holder rule keeps the move correct even
    /// if that request is lost. The request is sent at once, not left to the reconcile
    /// loop, so that the store's next open from its new slot does not wait for a pass.
    async fn ask_old_holder_to_park(&self, store: &StoreRecord) {
        let inner = self.inner();
        if let Some(holder) = store.holder
            && holder.slot != store.slot()
            && let Ok(Some(lease)) = inner.leases.get(holder.slot).await
            && lease.value.state != LeaseState::Parked
            && lease.value.generation == holder.generation
            && let Some(ask) = inner.ask_park.get()
        {
            ask(holder.slot, ParkReason::Moved, false).await;
        }
    }
}

#[utoipa::path(delete, path = "/v1/stores/{id}", tag = "stores",
    responses((status = 200, body = StoreView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn delete_store(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    owner_only(&edge, &c)?;
    let (store, _) = edge
        .store_access(&c, store_id(&id)?, StoreRole::Owner)
        .await?;
    if store.value.kind == StoreKind::Personal {
        return Err(ApiError::invalid_argument(
            "id",
            "The personal store cannot be deleted",
        ));
    }
    let now = edge.now();
    let inner = edge.inner();
    let noted = Mutex::new(Vec::new());
    let after = inner
        .stores
        .mark_deleted_with(
            store.value.user_id,
            store.value.id,
            now,
            edge.noting(&c, &noted),
        )
        .await
        .map_err(state_error)?;
    for event in noted.into_inner().unwrap_or_else(PoisonError::into_inner) {
        audit(after.value.id, &event);
    }
    edge.drop_open(store.value.id);
    // ponytail: no "close one store" call to the container; add one if a deleted normal
    // app's key must leave the shared container sooner than its next save or park.
    for slot in serving_slots(&inner.leases, &after.value)
        .await
        .map_err(state_error)?
    {
        request_park(&inner.leases, slot, ParkReason::Deleted, now)
            .await
            .map_err(state_error)?;
    }
    ok(&edge.store_view(&after.value, StoreRole::Owner))
}

#[utoipa::path(post, path = "/v1/stores/{id}/undelete", tag = "stores",
    responses((status = 200, body = StoreView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn undelete_store(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let (store, _) = edge
        .store_access(&c, store_id(&id)?, StoreRole::Owner)
        .await?;
    let noted = Mutex::new(Vec::new());
    let (_, after) = edge
        .inner()
        .stores
        .update_with(
            store.value.user_id,
            store.value.id,
            |s| match s.deleted_at_ms {
                None => Err(Refused(ApiError::new(
                    Code::Conflict,
                    "The store is not deleted",
                ))),
                Some(at) if edge.undo_window_passed(at) => Err(Refused(ApiError::new(
                    Code::Conflict,
                    "The undo period has passed",
                ))),
                Some(_) => {
                    s.deleted_at_ms = None;
                    Ok(())
                }
            },
            edge.noting(&c, &noted),
        )
        .await
        .map_err(|r| r.0)?;
    for event in noted.into_inner().unwrap_or_else(PoisonError::into_inner) {
        audit(after.value.id, &event);
    }
    ok(&edge.store_view(&after.value, StoreRole::Owner))
}

/// A refusal decided inside a record update, which then writes nothing.
struct Refused(ApiError);

impl From<StateError> for Refused {
    fn from(e: StateError) -> Self {
        Self(state_error(e))
    }
}

#[utoipa::path(get, path = "/v1/stores/{id}/keys", tag = "keys",
    responses((status = 200, body = Items<KeyView>), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn list_keys(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let (store, _) = edge
        .store_access(&c, store_id(&id)?, StoreRole::Viewer)
        .await?;
    let mut keys: Vec<_> = edge
        .inner()
        .api_keys
        .list(store.value.id)
        .await
        .map_err(state_error)?
        .into_iter()
        .map(|k| k.value.key)
        .collect();
    keys.sort_by_key(|k| std::cmp::Reverse((k.created_ms, k.id)));
    let left = edge.maker_left(&store.value).await?;
    // One read per maker: someone no longer in the app is named too.
    let mut names = HashMap::new();
    for k in &keys {
        if let std::collections::hash_map::Entry::Vacant(e) = names.entry(k.created_by) {
            let user = edge
                .inner()
                .users
                .get(k.created_by)
                .await
                .map_err(state_error)?;
            e.insert(user.and_then(|u| name_of(&u.value)));
        }
    }
    ok(&Items {
        items: keys
            .iter()
            .map(|k| KeyView::new(k, names[&k.created_by].clone(), left(k.created_by)))
            .collect(),
    })
}

/// A person's name as shown, if they gave one.
fn name_of(u: &User) -> Option<String> {
    u.name.as_ref().map(|n| n.expose().clone())
}

/// A new key's lifetime when its maker names none.
const DEFAULT_KEY_DAYS: u32 = 90;

/// A key's lifetime in days: what was asked, else `default`, within 1..=max.
fn lifetime_days(asked: Option<u32>, default: u32, max: u32) -> Result<i64, ApiError> {
    match asked.unwrap_or(default.min(max)) {
        d if (1..=max).contains(&d) => Ok(i64::from(d)),
        _ => Err(ApiError::invalid_argument(
            "expiresInDays",
            format!("expiresInDays must be between 1 and {max}"),
        )),
    }
}

/// A key's own lifetime in whole days, rounded up.
fn lifetime_of(k: &ApiKey) -> u32 {
    let day = knoggin_core::time::MILLIS_PER_DAY;
    let ms = k.key_expires_ms.saturating_sub(k.created_ms).max(0);
    u32::try_from(ms.saturating_add(day - 1) / day).unwrap_or(u32::MAX)
}

fn new_key(now: i64, days: i64) -> Result<(String, NewApiKey), ApiError> {
    let (secret, hash, prefix) = new_api_key().map_err(|_| {
        tracing::error!(kind = "random", "could not make an API key");
        ApiError::internal()
    })?;
    let key = NewApiKey {
        id: Uuid::now_v7(),
        hash,
        prefix,
        key_expires_ms: now.saturating_add(days * knoggin_core::time::MILLIS_PER_DAY),
    };
    Ok((secret, key))
}

fn key_error(e: StateError) -> ApiError {
    match e {
        StateError::StoreDeleted => ApiError::store_deleting(),
        StateError::LimitReached => {
            ApiError::new(Code::Conflict, "A store has at most 1,000 key records")
        }
        StateError::NotFound => ApiError::not_found("No such store or key"),
        other => state_error(other),
    }
}

/// A new key's permissions: `memory:read`, with `memory:write`, or with both and
/// `snapshots:manage`, in any order. Managing snapshots without writing is refused.
fn key_permissions(asked: &[String]) -> Result<Vec<Permission>, ApiError> {
    let has = |p: Permission| asked.iter().any(|a| a == p.as_str());
    let all = [
        Permission::Read,
        Permission::Write,
        Permission::ManageSnapshots,
    ];
    let known = asked.iter().all(|a| all.iter().any(|p| a == p.as_str()));
    let shape: Vec<Permission> = all.into_iter().filter(|p| has(*p)).collect();
    if !known || shape.len() != asked.len() || !has(Permission::Read) {
        return Err(ApiError::invalid_argument(
            "permissions",
            "permissions must be [\"memory:read\"], [\"memory:read\", \"memory:write\"] or [\"memory:read\", \"memory:write\", \"snapshots:manage\"]",
        ));
    }
    if has(Permission::ManageSnapshots) && !has(Permission::Write) {
        return Err(ApiError::invalid_argument(
            "permissions",
            "snapshots:manage needs memory:write",
        ));
    }
    Ok(shape)
}

#[utoipa::path(post, path = "/v1/stores/{id}/keys", tag = "keys", request_body = CreateKey,
    responses((status = 201, body = CreatedKey), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn create_key(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
    JsonBody(body): JsonBody<CreateKey>,
) -> Answer {
    q.finish()?;
    owner_only(&edge, &c)?;
    let (store, _) = edge
        .store_access(&c, store_id(&id)?, StoreRole::Admin)
        .await?;
    let name = checked_name("name", &body.name)?;
    let permissions = match body.permissions.as_deref() {
        None => vec![Permission::Read, Permission::Write],
        Some(asked) => key_permissions(asked)?,
    };
    let days = lifetime_days(
        body.expires_in_days,
        DEFAULT_KEY_DAYS,
        edge.inner().config.key_max_days,
    )?;
    if store.value.deleted_at_ms.is_some() {
        return Err(ApiError::store_deleting());
    }
    let now = edge.now();
    let (secret, new) = new_key(now, days)?;
    let event = edge.app_event(
        &c,
        AppAction::KeyCreated,
        None,
        Some(serde_json::json!({ "key": new.id, "name": name })),
    );
    let key = edge
        .inner()
        .api_keys
        .create_noted(
            store.value.user_id,
            c.user.value.id,
            store.value.id,
            new,
            Sensitive::new(name),
            permissions,
            now,
            edge.event_write(&store.value, &event)?.as_ref(),
        )
        .await
        .map_err(key_error)?;
    audit(store.value.id, &event);
    json(
        StatusCode::CREATED,
        &CreatedKey {
            key: KeyView::new(&key, name_of(&c.user.value), false),
            secret,
        },
    )
}

#[utoipa::path(post, path = "/v1/stores/{id}/keys/{keyId}/rotate", tag = "keys", request_body(content = Option<RotateKey>),
    responses((status = 201, body = CreatedKey), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn rotate_key(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path((id, key_id)): Path<(String, String)>,
    q: QueryMap,
    JsonBody(body): JsonBody<RotateKey>,
) -> Answer {
    q.finish()?;
    owner_only(&edge, &c)?;
    let (store, _) = edge
        .store_access(&c, store_id(&id)?, StoreRole::Admin)
        .await?;
    let key_id = path_id(&key_id)?;
    let old = edge
        .inner()
        .api_keys
        .list(store.value.id)
        .await
        .map_err(state_error)?
        .into_iter()
        .find(|k| k.value.key.id == key_id)
        .ok_or_else(|| ApiError::not_found("No such key"))?;
    if old.value.key.revoked_ms.is_some() {
        return Err(ApiError::new(Code::Conflict, "The key is already revoked"));
    }
    // The new key keeps the old one's lifetime unless another is asked for.
    let days = lifetime_days(
        body.expires_in_days,
        lifetime_of(&old.value.key),
        edge.inner().config.key_max_days,
    )?;
    if store.value.deleted_at_ms.is_some() {
        return Err(ApiError::store_deleting());
    }
    let now = edge.now();
    let (secret, new) = new_key(now, days)?;
    let event = edge.app_event(
        &c,
        AppAction::KeyRotated,
        None,
        Some(serde_json::json!({
            "key": new.id,
            "replaces": key_id,
            "name": old.value.key.name.expose(),
        })),
    );
    let key = match edge
        .inner()
        .api_keys
        .rotate_noted(
            store.value.user_id,
            c.user.value.id,
            store.value.id,
            key_id,
            new,
            now,
            edge.event_write(&store.value, &event)?.as_ref(),
        )
        .await
    {
        // Revoked in between.
        Err(StateError::NotFound) => {
            return Err(ApiError::new(Code::Conflict, "The key is already revoked"));
        }
        other => other.map_err(key_error)?,
    };
    audit(store.value.id, &event);
    json(
        StatusCode::CREATED,
        &CreatedKey {
            key: KeyView::new(&key, name_of(&c.user.value), false),
            secret,
        },
    )
}

#[utoipa::path(delete, path = "/v1/stores/{id}/keys/{keyId}", tag = "keys",
    responses((status = 204, description = "Revoked"), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn revoke_key(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path((id, key_id)): Path<(String, String)>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    owner_only(&edge, &c)?;
    let (store, _) = edge
        .store_access(&c, store_id(&id)?, StoreRole::Admin)
        .await?;
    let key_id = path_id(&key_id)?;
    let api_keys = &edge.inner().api_keys;
    let Some(key) = api_keys
        .list(store.value.id)
        .await
        .map_err(state_error)?
        .into_iter()
        .find(|k| k.value.key.id == key_id)
    else {
        return Err(key_error(StateError::NotFound));
    };
    // Revoking a revoked key changes nothing and records nothing.
    if key.value.key.revoked_ms.is_none() {
        let event = edge.app_event(
            &c,
            AppAction::KeyRevoked,
            None,
            Some(serde_json::json!({ "key": key_id, "name": key.value.key.name.expose() })),
        );
        let revoked = api_keys
            .revoke_noted(
                store.value.id,
                key_id,
                edge.now(),
                edge.event_write(&store.value, &event)?.as_ref(),
            )
            .await
            .map_err(key_error)?;
        if revoked.revoked_ms == Some(event.at_ms) {
            audit(store.value.id, &event);
        }
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[utoipa::path(delete, path = "/v1/account", tag = "account", request_body = DeleteAccount,
    responses((status = 200, body = AccountDeleted), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn delete_account(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    q: QueryMap,
    JsonBody(body): JsonBody<DeleteAccount>,
) -> Answer {
    q.finish()?;
    if body.confirm != "delete my data" {
        return Err(ApiError::invalid_argument(
            "confirm",
            "confirm must be exactly \"delete my data\"",
        ));
    }
    owner_only(&edge, &c)?;
    let cookie = match &c.credential {
        Credential::Cookie(h, _) => Some(h),
        _ => None,
    };
    let at = edge
        .mark_user_deleted(c.user.value.id, DeletedBy::Owner, cookie)
        .await?;
    if let Some(local) = &edge.inner().local {
        let keep = match &c.credential {
            Credential::LocalSession(h) => Some(*h),
            Credential::Local
            | Credential::ApiKey(..)
            | Credential::Oauth(_)
            | Credential::Cookie(..)
            | Credential::None => None,
        };
        local.forget_all_but(keep);
    }
    ok(&AccountDeleted {
        deleted_at: Timestamp::from_millis(at),
        delete_after: delete_after(at, edge.inner().config.soft_delete_days),
    })
}

#[utoipa::path(post, path = "/v1/account/undelete", tag = "account",
    responses((status = 200, body = SessionView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn undelete_account(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Extension(arrival): Extension<Arrival>,
    headers: HeaderMap,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let user = edge.unmark_user(&c.user).await?;
    let caller = Caller { user, ..c };
    let web = edge.web_sign_in(&arrival, &headers);
    let seen = SessionSeen::Caller(Box::new(caller));
    let app = edge.key_app(&seen).await?;
    ok(&edge.session_view(&seen, web, app))
}

impl EdgeState {
    async fn user_view(&self, user: &User) -> Result<UserView, ApiError> {
        let inner = self.inner();
        let app_count = inner
            .stores
            .list(user.id)
            .await
            .map_err(state_error)?
            .iter()
            .filter(|s| s.value.kind == StoreKind::App && s.value.deleted_at_ms.is_none())
            .count() as u64;
        let container = match inner
            .leases
            .get(Slot::User(user.id))
            .await
            .map_err(state_error)?
        {
            Some(l) if l.value.state != LeaseState::Parked => ContainerView {
                state: "active",
                since: Some(Timestamp::from_millis(l.value.state_since_ms)),
            },
            Some(l) => ContainerView {
                state: "parked",
                since: Some(Timestamp::from_millis(l.value.state_since_ms)),
            },
            None => ContainerView {
                state: "parked",
                since: None,
            },
        };
        Ok(UserView {
            id: user.id,
            name: user.name.as_ref().map(|n| n.expose().clone()),
            email: user.email.as_ref().map(|e| e.expose().clone()),
            is_admin: self.is_admin(user),
            created_at: Timestamp::from_millis(user.created_ms),
            last_active_on: user.last_active_day.clone(),
            app_count,
            container,
            deleted_at: user.deleted_at_ms.map(Timestamp::from_millis),
            deleted_by: user.deleted_by.map(|b| match b {
                DeletedBy::Owner => "self",
                DeletedBy::Admin => "admin",
            }),
            delete_after: user
                .deleted_at_ms
                .map(|t| delete_after(t, inner.config.soft_delete_days)),
        })
    }

    async fn other_user(&self, id: &str) -> Result<Versioned<User>, ApiError> {
        let id = UserId::from_uuid(path_id(id)?);
        self.inner()
            .users
            .get(id)
            .await
            .map_err(state_error)?
            .ok_or_else(|| ApiError::not_found("No such user"))
    }
}

#[utoipa::path(get, path = "/v1/users", tag = "admin",
    params(("limit" = Option<u32>, Query), ("cursor" = Option<String>, Query)),
    responses((status = 200, body = Page<UserView>), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn list_users(State(edge): Edge, mut q: QueryMap) -> Answer {
    let limit = q.number("limit")?.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err(ApiError::invalid_argument(
            "limit",
            "limit must be 1 to 200",
        ));
    }
    // The cursor is the last user's ID in its simple form, which is base64url text.
    let after = q
        .text("cursor")?
        .map(|c| {
            Uuid::try_parse(&c)
                .map(UserId::from_uuid)
                .map_err(|_| ApiError::invalid_argument("cursor", "the cursor is not valid"))
        })
        .transpose()?;
    q.finish()?;
    let page = edge
        .inner()
        .users
        .list(limit as usize, after)
        .await
        .map_err(state_error)?;
    let next_cursor = (page.len() == limit as usize)
        .then(|| page.last().map(|u| u.value.id.uuid().simple().to_string()))
        .flatten();
    let mut items = Vec::with_capacity(page.len());
    for u in &page {
        items.push(edge.user_view(&u.value).await?);
    }
    ok(&Page { items, next_cursor })
}

#[utoipa::path(get, path = "/v1/users/{id}/stores", tag = "admin",
    responses((status = 200, body = Items<StoreView>), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn user_stores(State(edge): Edge, Path(id): Path<String>, q: QueryMap) -> Answer {
    q.finish()?;
    let user = edge.other_user(&id).await?;
    let mut stores: Vec<StoreRecord> = edge
        .inner()
        .stores
        .list(user.value.id)
        .await
        .map_err(state_error)?
        .into_iter()
        .map(|s| s.value)
        .collect();
    stores.sort_by_cached_key(|s| {
        (
            s.kind != StoreKind::Personal,
            s.name.expose().to_lowercase(),
        )
    });
    let items = stores
        .iter()
        .map(|s| {
            let mut view = edge.store_view(s, StoreRole::Owner);
            view.owner.name = Some(user.value.name.as_ref().map(|name| name.expose().clone()));
            if s.shared {
                view.recoverable_by_admin = Some(s.deleted_at_ms.is_some_and(|at| {
                    user.value.deleted_at_ms == Some(at) && !edge.undo_window_passed(at)
                }));
            }
            view
        })
        .collect();
    ok(&Items { items })
}

async fn removal_preview(edge: &EdgeState, user: UserId) -> Answer {
    let items = edge
        .inner()
        .removal
        .preview_shared_apps(user)
        .await
        .map_err(state_error)?
        .into_iter()
        .map(|(app, successor)| SharedAppRemoval {
            id: app.id,
            name: app.name.into_inner(),
            successor: successor.map(|user| OwnerView {
                id: user.id,
                name: Some(user.name.or(user.email).map(Sensitive::into_inner)),
            }),
        })
        .collect();
    ok(&Items { items })
}

#[utoipa::path(get, path = "/v1/account/removal-preview", tag = "account",
    responses((status = 200, body = Items<SharedAppRemoval>), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn account_removal_preview(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    owner_only(&edge, &c)?;
    edge.may_share()?;
    removal_preview(&edge, c.user.value.id).await
}

#[utoipa::path(get, path = "/v1/users/{id}/removal-preview", tag = "admin",
    responses((status = 200, body = Items<SharedAppRemoval>), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn user_removal_preview(
    State(edge): Edge,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    edge.may_share()?;
    let user = edge.other_user(&id).await?;
    removal_preview(&edge, user.value.id).await
}

#[utoipa::path(delete, path = "/v1/users/{id}", tag = "admin",
    responses((status = 200, body = UserView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn remove_user(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let user = edge.other_user(&id).await?;
    if user.value.id == c.user.value.id {
        return Err(ApiError::invalid_argument(
            "id",
            "You cannot remove yourself",
        ));
    }
    edge.mark_user_deleted(user.value.id, DeletedBy::Admin, None)
        .await?;
    let user = edge.other_user(&id).await?;
    ok(&edge.user_view(&user.value).await?)
}

#[utoipa::path(post, path = "/v1/users/{id}/undelete", tag = "admin",
    responses((status = 200, body = UserView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn restore_user(State(edge): Edge, Path(id): Path<String>, q: QueryMap) -> Answer {
    q.finish()?;
    let user = edge.other_user(&id).await?;
    let after = edge.unmark_user(&user).await?;
    ok(&edge.user_view(&after.value).await?)
}

#[cfg(test)]
mod tests {
    use knoggin_core::time::MILLIS_PER_DAY;
    use knoggin_core::{Sensitive, StoreId, UserId};
    use uuid::Uuid;

    use super::*;

    #[test]
    fn a_lifetime_is_any_whole_number_of_days_up_to_the_maximum() {
        for d in [1, 7, 365] {
            assert_eq!(lifetime_days(Some(d), 90, 365).unwrap(), i64::from(d));
        }
        for d in [0, 366] {
            assert!(lifetime_days(Some(d), 90, 365).is_err(), "{d}");
        }
        assert_eq!(lifetime_days(None, 90, 365).unwrap(), 90);
        // The default never passes a lower maximum.
        assert_eq!(lifetime_days(None, 90, 30).unwrap(), 30);
        assert!(lifetime_days(Some(31), 90, 30).is_err());
    }

    /// An undo read the person as deleted by themselves; an admin's removal lands before
    /// the undo writes. The undo clears nothing, and the next undo, from a fresh read,
    /// revokes the keys.
    #[tokio::test]
    async fn an_undo_read_before_an_admins_removal_clears_nothing() {
        use std::sync::Arc;

        use knoggin_state::testing::{TestClock, test_field_keys};
        use knoggin_state::{ApiKeys, LocalFileDb, StateDb, Users};

        use crate::edge::{EdgeConfig, EdgeParts};

        let clock = TestClock::new();
        let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
        let fields = Arc::new(test_field_keys());
        let users = Users::new(db.clone(), fields.clone());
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
        let (_, hash, prefix) = new_api_key().unwrap();
        let key = api_keys
            .create(
                user,
                user,
                personal,
                NewApiKey {
                    id: Uuid::now_v7(),
                    hash,
                    prefix,
                    key_expires_ms: clock.now() + 90 * MILLIS_PER_DAY,
                },
                Sensitive::new("k".into()),
                vec![Permission::Read],
                clock.now(),
            )
            .await
            .unwrap();
        let parts = EdgeParts {
            db,
            field_keys: fields,
            clock: clock.clock(),
            host: None,
            local: None,
        };
        let config = EdgeConfig::local(Some("http://127.0.0.1:7690".into()), "0.1.0".into());
        let edge = EdgeState::new(config, parts).await.unwrap();
        let revoked = || async {
            api_keys
                .list(personal)
                .await
                .unwrap()
                .into_iter()
                .find(|k| k.value.key.id == key.id)
                .unwrap()
                .value
                .key
                .revoked_ms
        };

        edge.mark_user_deleted(user, DeletedBy::Owner, None)
            .await
            .unwrap();
        let stale = users.get(user).await.unwrap().unwrap();
        edge.mark_user_deleted(user, DeletedBy::Admin, None)
            .await
            .unwrap();
        let refused = edge.unmark_user(&stale).await.unwrap_err();
        assert_eq!(refused.code, Code::Conflict);
        let now = users.get(user).await.unwrap().unwrap().value;
        assert_eq!(now.deleted_by, Some(DeletedBy::Admin), "the removal stands");
        assert_eq!(now.deleted_at_ms, stale.value.deleted_at_ms);
        let store = edge.inner().stores.get(personal).await.unwrap().unwrap();
        assert!(
            store.value.deleted_at_ms.is_some(),
            "the store stays marked"
        );

        let fresh = users.get(user).await.unwrap().unwrap();
        edge.unmark_user(&fresh).await.unwrap();
        assert!(revoked().await.is_some(), "an admin's removal ends the key");
        assert_eq!(
            users.get(user).await.unwrap().unwrap().value.deleted_at_ms,
            None
        );
    }

    #[test]
    fn a_rotation_defaults_to_the_old_keys_lifetime_rounded_up() {
        let key = |lifetime_ms: i64| ApiKey {
            id: Uuid::now_v7(),
            store_id: StoreId::from_uuid(Uuid::now_v7()),
            user_id: UserId::from_uuid(Uuid::now_v7()),
            created_by: UserId::from_uuid(Uuid::now_v7()),
            name: Sensitive::new("k".into()),
            prefix: "abcdefgh".into(),
            permissions: vec![Permission::Read],
            created_ms: 1_000,
            key_expires_ms: 1_000 + lifetime_ms,
            last_used_day: None,
            revoked_ms: None,
        };
        assert_eq!(lifetime_of(&key(7 * MILLIS_PER_DAY)), 7);
        assert_eq!(lifetime_of(&key(7 * MILLIS_PER_DAY + 1)), 8);
        let old = lifetime_of(&key(180 * MILLIS_PER_DAY));
        assert_eq!(lifetime_days(None, old, 365).unwrap(), 180);
        assert_eq!(lifetime_days(None, old, 90).unwrap(), 90);
    }
}
