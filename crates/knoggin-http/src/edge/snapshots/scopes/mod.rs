// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot sets and restores across a person's private stores or the whole server.

pub(crate) mod restores;
pub(crate) mod sets;

use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::{StreamExt, TryStreamExt, stream};
use knoggin_state::record::StoreKind;
use knoggin_state::snapshots::{
    JobState, PickState, ScopePick, ScopeRestore, ScopeTarget, SnapshotScope, SnapshotScopes,
};

use super::*;

const PAGE: usize = 100;
const BATCH: usize = 8;

#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotScopeView {
    /// `user` or `server`.
    kind: &'static str,
    id: Option<UserId>,
}

impl From<SnapshotScope> for SnapshotScopeView {
    fn from(scope: SnapshotScope) -> Self {
        match scope {
            SnapshotScope::User(user) => Self {
                kind: "user",
                id: Some(user),
            },
            SnapshotScope::Server => Self {
                kind: "server",
                id: None,
            },
        }
    }
}

#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScopeStoreView {
    store_id: StoreId,
    name: String,
    shared: bool,
    deleted: bool,
    latest: Option<Timestamp>,
    snapshots: u64,
    kept: u64,
}

#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScopeSnapshots {
    items: Vec<sets::SetView>,
    restores: Vec<restores::JobView>,
    stores: Vec<ScopeStoreView>,
}

#[derive(Clone)]
struct ScopeAccess {
    scope: SnapshotScope,
    caller: Caller,
    /// An explicitly administrative route still needs current admin rights, including
    /// when it names the administrator's own user ID.
    admin_route: bool,
}

impl ScopeAccess {
    fn new(
        edge: &EdgeState,
        c: Caller,
        scope: SnapshotScope,
        admin_route: bool,
    ) -> Result<Self, ApiError> {
        if admin_route && edge.inner().config.role == Role::Local {
            return Err(ApiError::not_found("No such route"));
        }
        if admin_route && !c.is_admin {
            return Err(ApiError::permission_denied("This route needs an admin"));
        }
        Ok(Self {
            scope,
            caller: c,
            admin_route,
        })
    }

    fn actor(&self, edge: &EdgeState) -> Actor {
        if edge.inner().config.role == Role::Local {
            Actor::Local
        } else {
            Actor::User(self.caller.user.value.id)
        }
    }

    fn operator(&self) -> bool {
        self.scope != SnapshotScope::User(self.caller.user.value.id)
    }

    async fn caller_now(&self, edge: &EdgeState) -> Result<Caller, ApiError> {
        let mut caller = self.caller.clone();
        caller.user = edge
            .inner()
            .users
            .get(caller.user.value.id)
            .await
            .map_err(state_error)?
            .filter(|u| u.value.deleted_at_ms.is_none())
            .ok_or_else(|| ApiError::permission_denied("This account cannot manage snapshots."))?;
        if edge.inner().config.role == Role::Server
            && let Some(provider) = &edge.inner().oauth
            && !provider.config.open_sign_up
            && !crate::edge::check::stored_verified(&caller.user.value)
                .is_some_and(|email| provider.config.allowed(email))
        {
            return Err(crate::edge::check::not_allowed());
        }
        caller.is_admin = edge.is_admin(&caller.user.value);
        if self.admin_route && !caller.is_admin {
            return Err(ApiError::permission_denied("This route needs an admin"));
        }
        caller.server_admin_route = self.admin_route;
        Ok(caller)
    }

    fn check_record(&self, record: &StoreRecord) -> Result<(), ApiError> {
        if record.deleted_at_ms.is_some() {
            return Err(conflict("Undo the deletion first.").with_reason("deleted"));
        }
        if let SnapshotScope::User(user) = self.scope {
            if record.user_id != user {
                return Err(ApiError::permission_denied("This store left the scope."));
            }
            if record.shared {
                return Err(
                    conflict("Restore the shared app from its own screen.").with_reason("shared")
                );
            }
        }
        Ok(())
    }

    async fn store(&self, edge: &EdgeState, id: StoreId) -> Result<Acting, ApiError> {
        let caller = self.caller_now(edge).await?;
        if let SnapshotScope::User(user) = self.scope
            && let Some(r) = edge.inner().stores.get(id).await.map_err(state_error)?
            && r.value.shared
            && r.value.user_id != user
            && edge
                .inner()
                .members
                .get(id, user)
                .await
                .map_err(state_error)?
                .is_some()
        {
            if r.value.deleted_at_ms.is_some() {
                return Err(conflict("Undo the deletion first.").with_reason("deleted"));
            }
            return Err(
                conflict("Restore the shared app from its own screen.").with_reason("shared")
            );
        }
        let mut a = edge.acting(&caller, id, Act::Manage).await?;
        self.check_record(&a.store.value)?;
        a.operator = self.operator();
        Ok(a)
    }

    async fn stores(&self, edge: &EdgeState) -> Result<Vec<StoreId>, ApiError> {
        let ids = match self.scope {
            SnapshotScope::User(user) => Self::user_stores(edge, user)
                .await?
                .into_iter()
                .map(|r| r.value.id)
                .collect(),
            SnapshotScope::Server => knoggin_state::thin_targets(&*edge.inner().db)
                .await
                .map_err(state_error)?
                .into_iter()
                .map(|t| t.store)
                .collect(),
        };
        Ok(ids)
    }

    async fn user_stores(
        edge: &EdgeState,
        user: UserId,
    ) -> Result<Vec<Versioned<StoreRecord>>, ApiError> {
        let mut records = edge.inner().stores.list(user).await.map_err(state_error)?;
        let apps = edge
            .inner()
            .members
            .apps_of(user)
            .await
            .map_err(state_error)?;
        let mut shared = stream::iter(apps)
            .map(|app| async move {
                edge.inner()
                    .stores
                    .get(app.value.store_id)
                    .await
                    .map_err(state_error)
            })
            .buffer_unordered(BATCH);
        while let Some(record) = shared.next().await {
            if let Some(r) = record?
                && r.value.shared
                && r.value.user_id != user
            {
                records.push(r);
            }
        }
        Ok(records)
    }

    async fn check_target(&self, edge: &EdgeState) -> Result<(), ApiError> {
        if let SnapshotScope::User(user) = self.scope {
            edge.inner()
                .users
                .get(user)
                .await
                .map_err(state_error)?
                .ok_or_else(|| ApiError::not_found("No such user"))?;
        }
        Ok(())
    }

    async fn store_name(&self, edge: &EdgeState, id: StoreId) -> String {
        let Ok(Some(r)) = edge.inner().stores.get(id).await else {
            return id.to_string();
        };
        if let SnapshotScope::User(user) = self.scope
            && r.value.user_id != user
            && !(r.value.shared
                && edge
                    .inner()
                    .members
                    .get(id, user)
                    .await
                    .is_ok_and(|m| m.is_some()))
        {
            return id.to_string();
        }
        store_name(&r.value)
    }
}

fn parse_id(field: &str, text: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(text).map_err(|_| ApiError::invalid_argument(field, "not an ID"))
}

fn db(edge: &EdgeState) -> SnapshotScopes {
    SnapshotScopes::new(edge.inner().db.clone(), edge.inner().fields.clone())
}

fn store_name(record: &StoreRecord) -> String {
    match record.kind {
        StoreKind::Personal => "Personal store".into(),
        StoreKind::App => record.name.expose().clone(),
    }
}

async fn list(edge: EdgeState, access: ScopeAccess) -> Answer {
    let place = edge.place()?;
    access.check_target(&edge).await?;
    let db = db(&edge);
    let mut items = db.sets(access.scope).await.map_err(state_error)?;
    items.sort_unstable_by_key(|r| std::cmp::Reverse((r.value.at_ms, r.value.id)));
    let mut jobs = db.restores(access.scope).await.map_err(state_error)?;
    jobs.retain(|j| !j.value.dry_run);
    jobs.sort_unstable_by_key(|j| std::cmp::Reverse((j.value.at_ms, j.value.id)));
    let restores = jobs
        .into_iter()
        .take(10)
        .map(|job| restores::view(&edge, &access, &job.value, Vec::new(), None))
        .collect();

    let mut stores = Vec::new();
    if let SnapshotScope::User(user) = access.scope {
        let records = ScopeAccess::user_stores(&edge, user).await?;
        let mut results = stream::iter(records)
            .map(|rec| {
                let (edge, place) = (&edge, &place);
                async move {
                    let r = rec.value;
                    let mut result = ScopeStoreView {
                        store_id: r.id,
                        name: store_name(&r),
                        shared: r.shared,
                        deleted: r.deleted_at_ms.is_some(),
                        latest: None,
                        snapshots: 0,
                        kept: 0,
                    };
                    if result.deleted || result.shared {
                        return Ok::<_, ApiError>(result);
                    }
                    let files = place.files(r.id).await?;
                    let r = edge.reread(&r).await?;
                    result.latest = files
                        .iter()
                        .find(|f| Some(f.name.into()) == r.newest)
                        .map(|f| f.last_modified);
                    result.snapshots =
                        labels(&r, &files, edge.inner().config.retention_days, edge.now())
                            .into_iter()
                            .filter(Option::is_some)
                            .count() as u64;
                    result.kept = r
                        .marks
                        .iter()
                        .filter(|m| live(m, edge.now()).any(keeps))
                        .count() as u64;
                    Ok(result)
                }
            })
            .buffer_unordered(BATCH);
        while let Some(result) = results.next().await {
            stores.push(result?);
        }
        stores.sort_unstable_by(|a, b| {
            a.shared
                .cmp(&b.shared)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.store_id.cmp(&b.store_id))
        });
    }
    json(
        StatusCode::OK,
        &ScopeSnapshots {
            items: stream::iter(items)
                .map(|s| sets::view(&edge, &access, s.value, None))
                .buffered(BATCH)
                .try_collect()
                .await?,
            restores,
            stores,
        },
    )
}

macro_rules! scope_routes {
    ($router:expr, $base:literal, $list:ident, $new:ident, $set:ident, $edit:ident, $remove:ident, $restore:ident, $job:ident, $undo:ident) => {
        $router
            .route(concat!($base, "/snapshots"), get($list).post($new))
            .route(
                concat!($base, "/snapshots/{setId}"),
                get($set).patch($edit).delete($remove),
            )
            .route(concat!($base, "/restores"), post($restore))
            .route(concat!($base, "/restores/{restoreId}"), get($job))
            .route(concat!($base, "/restores/{restoreId}/undo"), post($undo))
    };
}

pub(crate) fn routes(edge: EdgeState) -> Router {
    let r = scope_routes!(
        Router::new(),
        "/v1/account",
        account_list,
        account_new,
        account_set,
        account_edit,
        account_remove,
        account_restore,
        account_job,
        account_undo
    );
    let r = scope_routes!(
        r,
        "/v1/users/{user}",
        user_list,
        user_new,
        user_set,
        user_edit,
        user_remove,
        user_restore,
        user_job,
        user_undo
    );
    scope_routes!(
        r,
        "/v1/admin",
        server_list,
        server_new,
        server_set,
        server_edit,
        server_remove,
        server_restore,
        server_job,
        server_undo
    )
    .with_state(edge)
}

#[utoipa::path(get, path = "/v1/account/snapshots", tag = "snapshots",
    responses((status = 200, body = ScopeSnapshots), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn account_list(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::User(c.user.value.id);
    let access = ScopeAccess::new(&edge, c, scope, false)?;
    list(edge, access).await
}

#[utoipa::path(post, path = "/v1/account/snapshots", tag = "snapshots",
    request_body = SnapshotNow,
    responses((status = 202, body = sets::SetView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn account_new(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    q: QueryMap,
    JsonBody(body): JsonBody<SnapshotNow>,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::User(c.user.value.id);
    let access = ScopeAccess::new(&edge, c, scope, false)?;
    sets::start(edge, access, body).await
}

#[utoipa::path(get, path = "/v1/account/snapshots/{setId}", tag = "snapshots",
    params(("setId" = Uuid, Path), ("failureCursor" = Option<Uuid>, Query)),
    responses((status = 200, body = sets::SetView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn account_set(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    mut q: QueryMap,
) -> Answer {
    let cursor = q
        .text("failureCursor")?
        .map(|id| parse_id("failureCursor", &id).map(StoreId::from_uuid))
        .transpose()?;
    q.finish()?;
    let scope = SnapshotScope::User(c.user.value.id);
    let access = ScopeAccess::new(&edge, c, scope, false)?;
    let id = parse_id("setId", &id)?;
    sets::get_set(edge, access, id, cursor).await
}

#[utoipa::path(patch, path = "/v1/account/snapshots/{setId}", tag = "snapshots",
    params(("setId" = Uuid, Path)),
    request_body = sets::SetUpdate,
    responses((status = 200, body = sets::SetView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn account_edit(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
    JsonBody(body): JsonBody<sets::SetUpdate>,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::User(c.user.value.id);
    let access = ScopeAccess::new(&edge, c, scope, false)?;
    let id = parse_id("setId", &id)?;
    sets::edit(edge, access, id, body).await
}

#[utoipa::path(delete, path = "/v1/account/snapshots/{setId}", tag = "snapshots",
    params(("setId" = Uuid, Path)),
    responses((status = 204, description = "Removed"), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn account_remove(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::User(c.user.value.id);
    let access = ScopeAccess::new(&edge, c, scope, false)?;
    let id = parse_id("setId", &id)?;
    sets::remove(edge, access, id).await
}

#[utoipa::path(post, path = "/v1/account/restores", tag = "snapshots",
    request_body = restores::ScopeRestoreRequest,
    responses((status = 202, body = restores::JobView), (status = 200, body = restores::JobView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn account_restore(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    q: QueryMap,
    JsonBody(body): JsonBody<restores::ScopeRestoreRequest>,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::User(c.user.value.id);
    let access = ScopeAccess::new(&edge, c, scope, false)?;
    restores::request(edge, access, body).await
}

#[utoipa::path(get, path = "/v1/account/restores/{restoreId}", tag = "snapshots",
    params(("restoreId" = Uuid, Path), ("cursor" = Option<String>, Query)),
    responses((status = 200, body = restores::JobView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn account_job(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    mut q: QueryMap,
) -> Answer {
    let cursor = q.text("cursor")?;
    q.finish()?;
    let scope = SnapshotScope::User(c.user.value.id);
    let access = ScopeAccess::new(&edge, c, scope, false)?;
    let id = parse_id("restoreId", &id)?;
    restores::get_job(edge, access, id, cursor).await
}

#[utoipa::path(post, path = "/v1/account/restores/{restoreId}/undo", tag = "snapshots",
    params(("restoreId" = Uuid, Path)),
    responses((status = 202, body = restores::JobView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn account_undo(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::User(c.user.value.id);
    let access = ScopeAccess::new(&edge, c, scope, false)?;
    let id = parse_id("restoreId", &id)?;
    restores::undo(edge, access, id).await
}

#[utoipa::path(get, path = "/v1/users/{user}/snapshots", tag = "snapshots",
    params(("user" = Uuid, Path)),
    responses((status = 200, body = ScopeSnapshots), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn user_list(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(user): Path<String>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::User(UserId::from_uuid(parse_id("user", &user)?));
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    list(edge, access).await
}

#[utoipa::path(post, path = "/v1/users/{user}/snapshots", tag = "snapshots",
    params(("user" = Uuid, Path)),
    request_body = SnapshotNow,
    responses((status = 202, body = sets::SetView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn user_new(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(user): Path<String>,
    q: QueryMap,
    JsonBody(body): JsonBody<SnapshotNow>,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::User(UserId::from_uuid(parse_id("user", &user)?));
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    sets::start(edge, access, body).await
}

#[utoipa::path(get, path = "/v1/users/{user}/snapshots/{setId}", tag = "snapshots",
    params(("user" = Uuid, Path), ("setId" = Uuid, Path), ("failureCursor" = Option<Uuid>, Query)),
    responses((status = 200, body = sets::SetView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn user_set(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path((user, id)): Path<(String, String)>,
    mut q: QueryMap,
) -> Answer {
    let cursor = q
        .text("failureCursor")?
        .map(|id| parse_id("failureCursor", &id).map(StoreId::from_uuid))
        .transpose()?;
    q.finish()?;
    let scope = SnapshotScope::User(UserId::from_uuid(parse_id("user", &user)?));
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    let id = parse_id("setId", &id)?;
    sets::get_set(edge, access, id, cursor).await
}

#[utoipa::path(patch, path = "/v1/users/{user}/snapshots/{setId}", tag = "snapshots",
    params(("user" = Uuid, Path), ("setId" = Uuid, Path)),
    request_body = sets::SetUpdate,
    responses((status = 200, body = sets::SetView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn user_edit(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path((user, id)): Path<(String, String)>,
    q: QueryMap,
    JsonBody(body): JsonBody<sets::SetUpdate>,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::User(UserId::from_uuid(parse_id("user", &user)?));
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    let id = parse_id("setId", &id)?;
    sets::edit(edge, access, id, body).await
}

#[utoipa::path(delete, path = "/v1/users/{user}/snapshots/{setId}", tag = "snapshots",
    params(("user" = Uuid, Path), ("setId" = Uuid, Path)),
    responses((status = 204, description = "Removed"), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn user_remove(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path((user, id)): Path<(String, String)>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::User(UserId::from_uuid(parse_id("user", &user)?));
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    let id = parse_id("setId", &id)?;
    sets::remove(edge, access, id).await
}

#[utoipa::path(post, path = "/v1/users/{user}/restores", tag = "snapshots",
    params(("user" = Uuid, Path)),
    request_body = restores::ScopeRestoreRequest,
    responses((status = 202, body = restores::JobView), (status = 200, body = restores::JobView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn user_restore(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(user): Path<String>,
    q: QueryMap,
    JsonBody(body): JsonBody<restores::ScopeRestoreRequest>,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::User(UserId::from_uuid(parse_id("user", &user)?));
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    restores::request(edge, access, body).await
}

#[utoipa::path(get, path = "/v1/users/{user}/restores/{restoreId}", tag = "snapshots",
    params(("user" = Uuid, Path), ("restoreId" = Uuid, Path), ("cursor" = Option<String>, Query)),
    responses((status = 200, body = restores::JobView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn user_job(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path((user, id)): Path<(String, String)>,
    mut q: QueryMap,
) -> Answer {
    let cursor = q.text("cursor")?;
    q.finish()?;
    let scope = SnapshotScope::User(UserId::from_uuid(parse_id("user", &user)?));
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    let id = parse_id("restoreId", &id)?;
    restores::get_job(edge, access, id, cursor).await
}

#[utoipa::path(post, path = "/v1/users/{user}/restores/{restoreId}/undo", tag = "snapshots",
    params(("user" = Uuid, Path), ("restoreId" = Uuid, Path)),
    responses((status = 202, body = restores::JobView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn user_undo(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path((user, id)): Path<(String, String)>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::User(UserId::from_uuid(parse_id("user", &user)?));
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    let id = parse_id("restoreId", &id)?;
    restores::undo(edge, access, id).await
}

#[utoipa::path(get, path = "/v1/admin/snapshots", tag = "snapshots",
    responses((status = 200, body = ScopeSnapshots), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn server_list(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::Server;
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    list(edge, access).await
}

#[utoipa::path(post, path = "/v1/admin/snapshots", tag = "snapshots",
    request_body = SnapshotNow,
    responses((status = 202, body = sets::SetView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn server_new(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    q: QueryMap,
    JsonBody(body): JsonBody<SnapshotNow>,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::Server;
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    sets::start(edge, access, body).await
}

#[utoipa::path(get, path = "/v1/admin/snapshots/{setId}", tag = "snapshots",
    params(("setId" = Uuid, Path), ("failureCursor" = Option<Uuid>, Query)),
    responses((status = 200, body = sets::SetView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn server_set(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    mut q: QueryMap,
) -> Answer {
    let cursor = q
        .text("failureCursor")?
        .map(|id| parse_id("failureCursor", &id).map(StoreId::from_uuid))
        .transpose()?;
    q.finish()?;
    let scope = SnapshotScope::Server;
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    let id = parse_id("setId", &id)?;
    sets::get_set(edge, access, id, cursor).await
}

#[utoipa::path(patch, path = "/v1/admin/snapshots/{setId}", tag = "snapshots",
    params(("setId" = Uuid, Path)),
    request_body = sets::SetUpdate,
    responses((status = 200, body = sets::SetView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn server_edit(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
    JsonBody(body): JsonBody<sets::SetUpdate>,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::Server;
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    let id = parse_id("setId", &id)?;
    sets::edit(edge, access, id, body).await
}

#[utoipa::path(delete, path = "/v1/admin/snapshots/{setId}", tag = "snapshots",
    params(("setId" = Uuid, Path)),
    responses((status = 204, description = "Removed"), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn server_remove(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::Server;
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    let id = parse_id("setId", &id)?;
    sets::remove(edge, access, id).await
}

#[utoipa::path(post, path = "/v1/admin/restores", tag = "snapshots",
    request_body = restores::ScopeRestoreRequest,
    responses((status = 202, body = restores::JobView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn server_restore(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    q: QueryMap,
    JsonBody(body): JsonBody<restores::ScopeRestoreRequest>,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::Server;
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    restores::request(edge, access, body).await
}

#[utoipa::path(get, path = "/v1/admin/restores/{restoreId}", tag = "snapshots",
    params(("restoreId" = Uuid, Path), ("cursor" = Option<String>, Query)),
    responses((status = 200, body = restores::JobView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn server_job(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    mut q: QueryMap,
) -> Answer {
    let cursor = q.text("cursor")?;
    q.finish()?;
    let scope = SnapshotScope::Server;
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    let id = parse_id("restoreId", &id)?;
    restores::get_job(edge, access, id, cursor).await
}

#[utoipa::path(post, path = "/v1/admin/restores/{restoreId}/undo", tag = "snapshots",
    params(("restoreId" = Uuid, Path)),
    responses((status = 202, body = restores::JobView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn server_undo(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    q.finish()?;
    let scope = SnapshotScope::Server;
    let access = ScopeAccess::new(&edge, c, scope, true)?;
    let id = parse_id("restoreId", &id)?;
    restores::undo(edge, access, id).await
}
