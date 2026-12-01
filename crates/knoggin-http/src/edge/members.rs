// SPDX-License-Identifier: AGPL-3.0-only
//! The people of a shared app and its "Changes to this app": list, add by email, change a
//! role, leave or take someone out, and read the changes. Sharing needs a server with
//! sign-in; elsewhere every route here answers `409 conflict`, reason `sharing_unavailable`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};

use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::routing::{delete, get, patch, post};
use axum::{Extension, Router};
use http::StatusCode;
use knoggin_core::ops::{Items, Page};
use knoggin_core::time::Timestamp;
use knoggin_core::{Sensitive, StoreId, UserId};
use knoggin_state::record::{
    AppAction, AppEvent, Member, MemberRole, ParkReason, Slot, StoreKind, StoreRecord, User,
};
use knoggin_state::{StateError, Versioned, Write, removal};
use serde_json::{Value, json};
use uuid::Uuid;

use super::access::StoreRole;
use super::check::{Caller, state_error};
use super::control::{Answer, json, ok, path_id, store_id};
use super::limits::rate_limited;
use super::shapes::{AddMember, ChangeMember, ChangeView, HandOver, MemberView};
use super::{AuthMode, EdgeState, Role};
use crate::error::{ApiError, Code};
use crate::store_api::extract::{JsonBody, QueryMap};

type Edge = State<EdgeState>;

/// Attempts to add someone, failed ones too, per person asking, in any hour.
const ADDS_PER_HOUR: usize = 30;
const HOUR_MS: i64 = 3_600_000;
/// People in one app, its owner included.
const MAX_PEOPLE: usize = 100;
/// Shared apps one person is in besides their own.
const MAX_MEMBERSHIPS: usize = 100;
/// A hand-over that lost a race to another change decides again this often, then answers
/// `unavailable`.
const HAND_OVER_TRIES: usize = 5;

/// The routes, over `edge`.
pub(crate) fn routes(edge: EdgeState) -> Router {
    Router::new()
        .route(
            "/v1/stores/{id}/members",
            get(list_members).post(add_member),
        )
        .route(
            "/v1/stores/{id}/members/{userId}",
            patch(change_member).delete(remove_member),
        )
        .route("/v1/stores/{id}/changes", get(list_changes))
        .route("/v1/stores/{id}/owner", post(hand_over))
        // A server admin's way in when a team is stuck: the same handlers, which tell the
        // two apart by `Caller::server_admin_route`.
        .route("/v1/admin/stores/{id}/members", get(admin_list_members))
        .route(
            "/v1/admin/stores/{id}/members/{userId}",
            delete(admin_remove_member),
        )
        .route("/v1/admin/stores/{id}/owner", post(admin_hand_over))
        .route("/v1/admin/stores/{id}/changes", get(admin_list_changes))
        .with_state(edge)
}

fn no_member() -> ApiError {
    ApiError::not_found("No such member")
}

fn member_role(text: &str) -> Result<MemberRole, ApiError> {
    match text {
        "admin" => Ok(MemberRole::Admin),
        "editor" => Ok(MemberRole::Editor),
        "viewer" => Ok(MemberRole::Viewer),
        _ => Err(ApiError::invalid_argument(
            "role",
            "role must be admin, editor or viewer",
        )),
    }
}

fn not_shared() -> ApiError {
    ApiError::new(Code::Conflict, "The owner must share this app first.").with_reason("not_shared")
}

/// A personal store never has people: every route of them answers as for an app that is
/// not shared.
fn app_only(store: &StoreRecord) -> Result<(), ApiError> {
    if store.kind == StoreKind::Personal {
        return Err(not_shared());
    }
    Ok(())
}

/// The times of each person's attempts to add someone, over the last hour.
#[derive(Debug, Default)]
pub(crate) struct AddLog(Mutex<HashMap<UserId, VecDeque<i64>>>);

impl AddLog {
    /// Counts an attempt by `user` at `now`, or answers `rate_limited` when they made 30 in
    /// the hour before it: at most 30 in any hour.
    fn take(&self, user: UserId, now: i64) -> Result<(), ApiError> {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // ponytail: a sweep of every recent caller per attempt; adds are rare.
        map.retain(|_, times| times.back().is_some_and(|t| now - t < HOUR_MS));
        let times = map.entry(user).or_default();
        while times.front().is_some_and(|t| now - t >= HOUR_MS) {
            times.pop_front();
        }
        if let Some(first) = times.front().filter(|_| times.len() >= ADDS_PER_HOUR) {
            let wait = (first + HOUR_MS - now + 999) / 1000;
            metrics::counter!("knoggin_rate_limited_total", "kind" => "member_add").increment(1);
            return Err(rate_limited(u32::try_from(wait.max(1)).unwrap_or(3600)));
        }
        times.push_back(now);
        Ok(())
    }
}

/// The answer to a refused membership write.
fn member_error(e: StateError) -> ApiError {
    match e {
        StateError::NotShared => not_shared(),
        StateError::StoreDeleted => ApiError::store_deleting(),
        StateError::AlreadyExists => {
            ApiError::new(Code::AlreadyExists, "This person is in the app already.")
        }
        StateError::NotFound => no_member(),
        e => state_error(e),
    }
}

pub use knoggin_state::members::audit;

/// The audit lines of the entries [`EdgeState::noting_with`] kept, once their write is done.
pub(crate) fn audit_noted(store: StoreId, noted: Mutex<Vec<AppEvent>>) {
    for event in noted.into_inner().unwrap_or_else(PoisonError::into_inner) {
        audit(store, &event);
    }
}

impl EdgeState {
    /// Sharing needs a server with sign-in: a local install and a server with sign-in off
    /// have one user.
    pub(crate) fn may_share(&self) -> Result<(), ApiError> {
        let c = &self.inner().config;
        if c.role == Role::Server && c.auth_mode == AuthMode::Oauth {
            return Ok(());
        }
        Err(
            ApiError::new(Code::Conflict, "Sharing needs a server with sign-in.")
                .with_reason("sharing_unavailable"),
        )
    }

    /// An entry of `action` by the person `c`, now.
    pub(crate) fn app_event(
        &self,
        c: &Caller,
        action: AppAction,
        subject: Option<UserId>,
        detail: Option<Value>,
    ) -> AppEvent {
        self.event_by(Some(c), action, subject, detail)
    }

    /// An entry of `action` by the person `c`, or by the system with none (a change undone
    /// because the request could not finish), now.
    pub(crate) fn event_by(
        &self,
        c: Option<&Caller>,
        action: AppAction,
        subject: Option<UserId>,
        detail: Option<Value>,
    ) -> AppEvent {
        AppEvent {
            id: Uuid::now_v7(),
            at_ms: self.now(),
            actor: c.map(|c| c.user.value.id),
            actor_key: None,
            as_server_admin: c.is_some_and(|c| c.server_admin_route),
            action,
            subject,
            detail: detail.map(|d| Sensitive::new(d.to_string())),
        }
    }

    /// The write of `event` into `store`'s changes; none for a store that is not shared,
    /// which gets the audit line alone.
    pub(crate) fn event_write(
        &self,
        store: &StoreRecord,
        event: &AppEvent,
    ) -> Result<Option<Write>, ApiError> {
        if !store.shared {
            return Ok(None);
        }
        self.inner()
            .members
            .event_write(store.id, event)
            .map(Some)
            .map_err(state_error)
    }

    /// The entries a change of a store record from `old` to `new` by `c` makes: sharing on
    /// or off, a new name, a deletion and its undo.
    fn record_changes(&self, c: &Caller, old: &StoreRecord, new: &StoreRecord) -> Vec<AppEvent> {
        let mut out = Vec::new();
        if old.shared != new.shared {
            let action = if new.shared {
                AppAction::SharingOn
            } else {
                AppAction::SharingOff
            };
            out.push(self.app_event(c, action, None, None));
        }
        if old.name != new.name {
            let detail = json!({ "from": old.name.expose(), "to": new.name.expose() });
            out.push(self.app_event(c, AppAction::AppRenamed, None, Some(detail)));
        }
        match (old.deleted_at_ms, new.deleted_at_ms) {
            (None, Some(_)) => out.push(self.app_event(c, AppAction::AppDeleted, None, None)),
            (Some(_), None) => out.push(self.app_event(c, AppAction::AppUndeleted, None, None)),
            _ => {}
        }
        out
    }

    /// The `extra` of a store record update by `c`: the writes of its entries
    /// ([`Self::record_changes`]), as in [`Self::noting_with`].
    pub(crate) fn noting<'a>(
        &'a self,
        c: &'a Caller,
        noted: &'a Mutex<Vec<AppEvent>>,
    ) -> impl Fn(&Versioned<StoreRecord>, &StoreRecord) -> Result<Vec<Write>, StateError> + 'a {
        self.noting_with(noted, move |old, new| self.record_changes(c, old, new))
    }

    /// The `extra` of a store record update: the writes of the entries `events` finds
    /// between the record as read and as decided, for an app that is shared or was until
    /// this change. It keeps them in `noted`, for every store, for their audit lines once
    /// the write is done ([`audit_noted`]).
    pub(crate) fn noting_with<'a>(
        &'a self,
        noted: &'a Mutex<Vec<AppEvent>>,
        events: impl Fn(&StoreRecord, &StoreRecord) -> Vec<AppEvent> + 'a,
    ) -> impl Fn(&Versioned<StoreRecord>, &StoreRecord) -> Result<Vec<Write>, StateError> + 'a {
        move |old, new| {
            let old = &old.value;
            let found = events(old, new);
            let writes = if old.shared || new.shared {
                found
                    .iter()
                    .map(|e| self.inner().members.event_write(new.id, e))
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                Vec::new()
            };
            *noted.lock().unwrap_or_else(PoisonError::into_inner) = found;
            Ok(writes)
        }
    }

    /// The person `user` as one row of the member list.
    fn member_view(
        &self,
        user: &User,
        role: StoreRole,
        member: Option<&Member>,
        store: &StoreRecord,
    ) -> MemberView {
        let (joined, since) = member.map_or((store.created_ms, store.created_ms), |m| {
            (m.joined_ms, m.role_since_ms)
        });
        MemberView {
            user_id: user.id,
            name: user.name.as_ref().map(|n| n.expose().clone()),
            email: user.email.as_ref().map(|e| e.expose().clone()),
            role,
            joined_at: Timestamp::from_millis(joined),
            role_since: Timestamp::from_millis(since),
            added_by: member.and_then(|m| m.added_by),
            status: if user.deleted_at_ms.is_some() {
                "deleted"
            } else {
                "active"
            },
        }
    }

    async fn user(&self, id: UserId) -> Result<Option<Versioned<User>>, ApiError> {
        self.inner().users.get(id).await.map_err(state_error)
    }
}

#[utoipa::path(get, path = "/v1/stores/{id}/members", tag = "members",
    responses((status = 200, body = Items<MemberView>), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn list_members(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    edge.may_share()?;
    let (store, _) = edge
        .store_access(&c, store_id(&id)?, StoreRole::Viewer)
        .await?;
    let store = &store.value;
    app_only(store)?;
    // Every person's record is read; one that cannot be read fails the whole list.
    let owner = edge
        .user(store.user_id)
        .await?
        .ok_or_else(|| ApiError::unavailable(1))?;
    let mut items = vec![edge.member_view(&owner.value, StoreRole::Owner, None, store)];
    let mut members = edge
        .inner()
        .members
        .list(store.id)
        .await
        .map_err(state_error)?;
    members.sort_by_key(|m| (m.value.joined_ms, m.value.user_id));
    for m in &members {
        // A person erased a moment ago, whose membership goes with them.
        if let Some(u) = edge.user(m.value.user_id).await? {
            items.push(edge.member_view(&u.value, m.value.role.into(), Some(&m.value), store));
        }
    }
    ok(&Items { items })
}

#[utoipa::path(post, path = "/v1/stores/{id}/members", tag = "members", request_body = AddMember,
    responses((status = 201, body = MemberView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn add_member(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
    JsonBody(body): JsonBody<AddMember>,
) -> Answer {
    q.finish()?;
    edge.may_share()?;
    let (store, _) = edge
        .store_access(&c, store_id(&id)?, StoreRole::Admin)
        .await?;
    // Counted before anything is looked up, so that the route cannot be used to find out
    // quickly who has an account here.
    edge.inner().adds.take(c.user.value.id, edge.now())?;
    let store = store.value;
    if store.deleted_at_ms.is_some() {
        return Err(ApiError::store_deleting());
    }
    if !store.shared {
        return Err(not_shared());
    }
    let role = member_role(&body.role)?;
    let email = body.email.trim();
    if email.is_empty() || !email.is_ascii() || !email.contains('@') {
        return Err(ApiError::invalid_argument(
            "email",
            "email must be an address in ASCII",
        ));
    }
    let inner = edge.inner();
    let found: Vec<_> = inner
        .users
        .find_by_email(&email.to_lowercase())
        .await
        .map_err(state_error)?
        .into_iter()
        .filter(|u| u.value.deleted_at_ms.is_none())
        .collect();
    let person = match found.as_slice() {
        [] => {
            return Err(ApiError::not_found(
                "No one on this server signs in with that address. They need to sign in once first.",
            )
            .with_reason("no_such_user"));
        }
        [one] => one,
        _ => {
            return Err(ApiError::new(
                Code::Conflict,
                "More than one account uses this address. Ask a server admin.",
            )
            .with_reason("ambiguous_email"));
        }
    };
    let members = &inner.members;
    // ponytail: both bounds are counted before the write, and the add limit is kept per
    // router, so adds racing on several routers can pass a bound by a few; a counter item
    // written with the membership if an exact bound is ever needed.
    let people = members.list(store.id).await.map_err(state_error)?;
    if person.value.id == store.user_id || people.iter().any(|m| m.value.user_id == person.value.id)
    {
        return Err(member_error(StateError::AlreadyExists));
    }
    if people.len() + 1 >= MAX_PEOPLE {
        return Err(
            ApiError::new(Code::ResourceExhausted, "An app has at most 100 people.")
                .with_reason("member_limit"),
        );
    }
    if members
        .apps_of(person.value.id)
        .await
        .map_err(state_error)?
        .len()
        >= MAX_MEMBERSHIPS
    {
        return Err(ApiError::new(
            Code::ResourceExhausted,
            "This person is in 100 shared apps already.",
        )
        .with_reason("membership_limit"));
    }
    let now = edge.now();
    let member = Member {
        store_id: store.id,
        user_id: person.value.id,
        role,
        joined_ms: now,
        role_since_ms: now,
        added_by: Some(c.user.value.id),
    };
    let event = edge.app_event(
        &c,
        AppAction::MemberAdded,
        Some(person.value.id),
        Some(json!({ "role": role.as_str() })),
    );
    members
        .add_for(&member, person, &event)
        .await
        .map_err(member_error)?;
    audit(store.id, &event);
    json(
        StatusCode::CREATED,
        &edge.member_view(&person.value, role.into(), Some(&member), &store),
    )
}

#[utoipa::path(patch, path = "/v1/stores/{id}/members/{userId}", tag = "members", request_body = ChangeMember,
    responses((status = 200, body = MemberView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn change_member(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path((id, user)): Path<(String, String)>,
    q: QueryMap,
    JsonBody(body): JsonBody<ChangeMember>,
) -> Answer {
    q.finish()?;
    edge.may_share()?;
    let (store, _) = edge
        .store_access(&c, store_id(&id)?, StoreRole::Admin)
        .await?;
    let store = store.value;
    app_only(&store)?;
    let target = UserId::from_uuid(path_id(&user)?);
    let role = member_role(&body.role)?;
    if target == store.user_id {
        return Err(ApiError::permission_denied(format!(
            "The owner's role cannot change. The owner can hand the app over with POST \
                 /v1/stores/{}/owner.",
            store.id
        )));
    }
    let members = &edge.inner().members;
    let current = members
        .get(store.id, target)
        .await
        .map_err(state_error)?
        .ok_or_else(no_member)?;
    let event = edge.app_event(
        &c,
        AppAction::MemberRoleChanged,
        Some(target),
        Some(json!({ "from": current.value.role.as_str(), "to": role.as_str() })),
    );
    let after = members
        .set_role(store.id, target, role, &event)
        .await
        .map_err(member_error)?;
    if after.role_since_ms == event.at_ms {
        audit(store.id, &event);
    }
    let person = edge.user(target).await?.ok_or_else(no_member)?;
    ok(&edge.member_view(&person.value, after.role.into(), Some(&after), &store))
}

#[utoipa::path(delete, path = "/v1/stores/{id}/members/{userId}", tag = "members",
    params(("revokeKeys" = Option<bool>, Query, description = "Revoke the live keys the person made; default true. Ignored when you leave")),
    responses((status = 204, description = "Out of the app"), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn remove_member(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path((id, user)): Path<(String, String)>,
    mut q: QueryMap,
) -> Answer {
    let revoke_keys = q.flag("revokeKeys", true)?;
    q.finish()?;
    edge.may_share()?;
    let target = UserId::from_uuid(path_id(&user)?);
    let leaving = target == c.user.value.id;
    let least = if leaving {
        StoreRole::Viewer
    } else {
        StoreRole::Admin
    };
    let (store, _) = edge.store_access(&c, store_id(&id)?, least).await?;
    let store = store.value;
    app_only(&store)?;
    if target == store.user_id {
        return Err(if leaving {
            ApiError::new(
                Code::Conflict,
                format!(
                    "Hand the app to someone else first: POST /v1/stores/{}/owner.",
                    store.id
                ),
            )
        } else {
            ApiError::permission_denied("An app admin cannot remove the owner.")
        });
    }
    let inner = edge.inner();
    if inner
        .members
        .get(store.id, target)
        .await
        .map_err(state_error)?
        .is_none()
    {
        return Err(no_member());
    }
    let now = edge.now();
    // Keys of someone who leaves stay; those of someone taken out are revoked unless the
    // app admin asks to keep them.
    let revoke: Vec<Uuid> = if leaving || !revoke_keys {
        Vec::new()
    } else {
        inner
            .api_keys
            .list(store.id)
            .await
            .map_err(state_error)?
            .into_iter()
            .map(|k| k.value.key)
            .filter(|k| k.created_by == target && k.is_active(now))
            .map(|k| k.id)
            .collect()
    };
    let (action, detail) = if leaving {
        (AppAction::MemberLeft, None)
    } else {
        (
            AppAction::MemberRemoved,
            Some(json!({ "revokedKeys": revoke.len() })),
        )
    };
    let event = edge.app_event(&c, action, Some(target), detail);
    inner
        .members
        .remove(store.id, target, &event, &revoke, now)
        .await
        .map_err(member_error)?;
    audit(store.id, &event);
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[utoipa::path(get, path = "/v1/stores/{id}/changes", tag = "members",
    params(("limit" = Option<u32>, Query), ("cursor" = Option<String>, Query)),
    responses((status = 200, body = Page<ChangeView>), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn list_changes(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    mut q: QueryMap,
) -> Answer {
    let limit = q.number("limit")?.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err(ApiError::invalid_argument(
            "limit",
            "limit must be 1 to 200",
        ));
    }
    // The cursor is the last entry's ID in its simple form.
    let after = q
        .text("cursor")?
        .map(|c| {
            Uuid::try_parse(&c)
                .map_err(|_| ApiError::invalid_argument("cursor", "the cursor is not valid"))
        })
        .transpose()?;
    q.finish()?;
    edge.may_share()?;
    let (store, _) = edge
        .store_access(&c, store_id(&id)?, StoreRole::Admin)
        .await?;
    app_only(&store.value)?;
    let events = edge
        .inner()
        .members
        .events(store.value.id, limit as usize, after)
        .await
        .map_err(state_error)?;
    let next_cursor = (events.len() == limit as usize)
        .then(|| events.last().map(|e| e.id.simple().to_string()))
        .flatten();
    let items = events
        .into_iter()
        .map(|e| ChangeView {
            id: e.id,
            at: Timestamp::from_millis(e.at_ms),
            actor: e.actor,
            actor_key: e.actor_key,
            as_server_admin: e.as_server_admin,
            action: e.action.as_str(),
            subject: e.subject,
            detail: e.detail.and_then(|d| serde_json::from_str(d.expose()).ok()),
        })
        .collect();
    ok(&Page { items, next_cursor })
}

#[utoipa::path(post, path = "/v1/stores/{id}/owner", tag = "members", request_body = HandOver,
    responses((status = 204, description = "The person owns the app now"), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn hand_over(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
    JsonBody(body): JsonBody<HandOver>,
) -> Answer {
    q.finish()?;
    edge.may_share()?;
    // The owner hands their app over; a server admin names an owner on their own route.
    let by_admin = c.server_admin_route;
    let least = if by_admin {
        StoreRole::Admin
    } else {
        StoreRole::Owner
    };
    let id = store_id(&id)?;
    let target = body.user_id;
    let inner = edge.inner();
    for _ in 0..HAND_OVER_TRIES {
        let (store, _) = edge.store_access(&c, id, least).await?;
        let r = &store.value;
        if !r.shared || r.kind != StoreKind::App {
            return Err(not_shared());
        }
        if target == r.user_id {
            return Err(ApiError::invalid_argument(
                "userId",
                "This person owns the app already",
            ));
        }
        let member = inner
            .members
            .get(r.id, target)
            .await
            .map_err(state_error)?
            .ok_or_else(no_member)?;
        if !by_admin && member.value.role != MemberRole::Admin {
            return Err(ApiError::new(
                Code::Conflict,
                "Only an app admin can become the owner. Make them an app admin first.",
            ));
        }
        let person = edge
            .user(target)
            .await?
            .filter(|u| u.value.deleted_at_ms.is_none())
            .ok_or_else(no_member)?;
        let owner = edge
            .user(r.user_id)
            .await?
            .ok_or_else(|| ApiError::unavailable(2))?;
        let owner_mark = owner.value.deleted_at_ms;
        let owner_removed = owner_mark.is_some();
        if owner_removed && !by_admin {
            return Err(ApiError::permission_denied("This needs the owner"));
        }
        // A server admin's new owner brings back an app deleted with its owner, during
        // its undo period; an app its owner deleted stays deleted, as only they undo it.
        let undelete = r.deleted_at_ms.is_some();
        if undelete {
            let with_owner = owner_mark == r.deleted_at_ms;
            if !(by_admin && with_owner) {
                return Err(ApiError::store_deleting());
            }
            if r.deleted_at_ms
                .is_some_and(|at| edge.undo_window_passed(at))
            {
                return Err(ApiError::new(Code::Conflict, "The undo period has passed"));
            }
        }
        let limit = inner.config.shared_apps_per_user;
        // The owner is asked to rename on a clash; a server admin cannot rename someone
        // else's app, so the app gets a free name as in a takeover.
        let name = if by_admin {
            let theirs = inner.stores.list(target).await.map_err(state_error)?;
            removal::free_name(&theirs, r.name.expose())
        } else {
            r.name.expose().clone()
        };
        let now = edge.now();
        // The old owner stays as an app admin, unless they are being removed.
        // ponytail: like a direct add, this can take their membership count over its bound.
        let stays = (!owner_removed).then_some(Member {
            store_id: r.id,
            user_id: r.user_id,
            role: MemberRole::Admin,
            joined_ms: r.created_ms,
            role_since_ms: now,
            added_by: None,
        });
        let event = edge.app_event(
            &c,
            AppAction::OwnerChanged,
            Some(target),
            Some(json!({ "from": r.user_id, "to": target })),
        );
        match inner
            .stores
            .transfer(
                &store,
                &owner,
                &member,
                &person,
                u64::from(limit),
                Sensitive::new(name),
                stays.as_ref(),
                undelete,
                &event,
            )
            .await
        {
            Ok(_) => {
                audit(r.id, &event);
                edge.park_moved(r.id).await;
                return Ok(StatusCode::NO_CONTENT.into_response());
            }
            Err(StateError::AlreadyExists) if !by_admin => {
                return Err(ApiError::new(
                    Code::AlreadyExists,
                    "The new owner has an app of this name already. Rename the app first.",
                ));
            }
            Err(StateError::Conflict | StateError::AlreadyExists) => {}
            Err(StateError::LimitReached) => {
                let name = person
                    .value
                    .name
                    .as_ref()
                    .map_or("This person", |n| n.expose());
                return Err(ApiError::new(
                    Code::ResourceExhausted,
                    format!(
                        "{name} already owns {limit} shared {}.",
                        if limit == 1 { "app" } else { "apps" }
                    ),
                )
                .with_reason("shared_app_limit"));
            }
            Err(e) => return Err(state_error(e)),
        }
    }
    Err(ApiError::unavailable(2))
}

impl EdgeState {
    /// After a hand-over: the app's container is asked to park once, so that it is
    /// charged to the new owner from its next claim. Requests meanwhile wait for the next
    /// container.
    async fn park_moved(&self, store: StoreId) {
        let inner = self.inner();
        let slot = Slot::Store(store);
        if let Some(ask) = inner.ask_park.get() {
            ask(slot, ParkReason::Moved, true).await;
        }
    }
}

// A server admin's routes run the handlers above; these give them their own place in the
// API document.

#[utoipa::path(get, path = "/v1/admin/stores/{id}/members", tag = "admin",
    responses((status = 200, body = Items<MemberView>), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn admin_list_members(
    edge: Edge,
    c: Extension<Caller>,
    id: Path<String>,
    q: QueryMap,
) -> Answer {
    list_members(edge, c, id, q).await
}

#[utoipa::path(delete, path = "/v1/admin/stores/{id}/members/{userId}", tag = "admin",
    params(("revokeKeys" = Option<bool>, Query, description = "Revoke the live keys the person made; default true")),
    responses((status = 204, description = "Out of the app"), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn admin_remove_member(
    edge: Edge,
    c: Extension<Caller>,
    ids: Path<(String, String)>,
    q: QueryMap,
) -> Answer {
    remove_member(edge, c, ids, q).await
}

#[utoipa::path(post, path = "/v1/admin/stores/{id}/owner", tag = "admin", request_body = HandOver,
    responses((status = 204, description = "The person owns the app now; an app deleted with its owner is back"), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn admin_hand_over(
    edge: Edge,
    c: Extension<Caller>,
    id: Path<String>,
    q: QueryMap,
    body: JsonBody<HandOver>,
) -> Answer {
    hand_over(edge, c, id, q, body).await
}

#[utoipa::path(get, path = "/v1/admin/stores/{id}/changes", tag = "admin",
    params(("limit" = Option<u32>, Query), ("cursor" = Option<String>, Query)),
    responses((status = 200, body = Page<ChangeView>), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn admin_list_changes(
    edge: Edge,
    c: Extension<Caller>,
    id: Path<String>,
    q: QueryMap,
) -> Answer {
    list_changes(edge, c, id, q).await
}
