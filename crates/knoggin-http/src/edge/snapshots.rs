// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot management on one store: the list, Snapshot now, keep, delete, names and notes,
//! and restore with cancel and undo. The checks, the limits and the marks are the same in
//! both modes; what differs (where the files are, and how one store is saved, closed and
//! opened) sits behind [`SnapshotPlace`], which the process sets once
//! ([`EdgeState::set_snapshot_place`]). Until it is set the routes answer as unknown routes,
//! after the store check.
//!
//! Each route comes twice: under `/v1/stores/{id}` for people, and with no store ID for the
//! store the credential selects (`access::SELECTED_HERE`), the only ones an API key or an
//! access token reaches. A key lists with any permission, takes a snapshot with
//! `memory:write`, and does the rest with `snapshots:manage`; an access token lists and
//! takes snapshots. Neither ever brings forgotten memories back.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Extension, Router};
use http::{HeaderValue, StatusCode, header};
use knoggin_core::Sensitive;
use knoggin_core::snapshot::{
    HOUR_MS, MarkKind, RetainedBecause, SnapshotFile, SnapshotName, SnapshotObject, UNDO_WINDOW_MS,
    path,
};
use knoggin_core::time::{MILLIS_PER_DAY, Timestamp};
use knoggin_core::{StoreId, UserId};
use knoggin_state::record::{
    Account, Actor, AppAction, AppEvent, BeginRefused, Keeper, KeeperId, Mark, MarksFull, Newest,
    PendingPurge, ReplacedKeep, RestoreAsk, RestoreRefused, RestoreState, SnapshotText,
    StoreRecord, StoreRestore,
};
use knoggin_state::snapshots::{SnapshotScope, SnapshotScopes};
use knoggin_state::{StateError, Versioned};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use super::access::StoreRole;
use super::check::{Caller, Credential, state_error};
use super::members::audit_noted;
use super::{EdgeState, Role};
use crate::ctx::RequestContext;
use crate::error::{ApiError, Code};
use crate::store_api::extract::{JsonBody, QueryMap};
use knoggin_state::record::Permission;
pub use scopes::restores::ScopeSelection;

pub(crate) mod scopes;

/// Manual snapshots one store may hold that nobody keeps.
pub const MANUAL_PER_STORE: usize = 20;
/// Of those, made by API keys and access tokens; past it the oldest of theirs is replaced.
pub const KEY_MANUAL_PER_STORE: usize = 5;
/// At most one Snapshot now that has to save the store, per store and minute.
const FORCED_SAVE_GAP_MS: i64 = 60_000;
/// The longest note.
const NOTE_CHARS: usize = 500;

/// One call on a store, as the router sends it to a container or the daemon makes it in
/// process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreVerb {
    /// Saves the store now if it is open with unsaved changes.
    Save,
    /// Saves the store, then closes it. Nothing else pauses.
    Close,
    /// Opens the store, as a request would; a store that could not be opened is tried
    /// again at once.
    Open,
    /// Opens the store and waits for a standalone full copy.
    Compact,
}

/// Why a hosted deployment in mixed mode refuses explicit full copies.
pub const HOSTED_FULL_COPY_UNAVAILABLE: &str =
    "Hosted full copy is unavailable while older writers are eligible.";

/// Where a mode keeps a store's snapshots, and how it saves, closes and opens one store.
#[async_trait]
pub trait SnapshotPlace: Send + Sync {
    /// The store's snapshot files. Afterwards the store's record names its newest.
    async fn files(&self, store: StoreId) -> Result<Vec<SnapshotObject>, ApiError>;
    /// An independent lookup to confirm whether a snapshot still has a file.
    async fn snapshot_exists(&self, store: StoreId, name: SnapshotName) -> Result<bool, ApiError> {
        Ok(self.files(store).await?.iter().any(|o| o.name == name))
    }
    /// Whether the store has changes no snapshot holds yet. A confirmed closed store
    /// returns false. An opening store whose dirty state is still unknown returns an error.
    async fn unsaved(&self, store: StoreId) -> Result<bool, ApiError>;
    /// Whether a container or the daemon currently has the store open.
    async fn is_open(&self, store: StoreId) -> Result<bool, ApiError>;
    /// One call. Once `Save` or `Close` answers, the store's record names its newest
    /// snapshot.
    async fn call(&self, store: StoreId, verb: StoreVerb) -> Result<(), ApiError>;
    /// Saves a standalone full copy and returns the exact point selected under the save lock.
    async fn compact(&self, _store: StoreId) -> Result<SnapshotName, ApiError> {
        Err(ApiError::invalid_argument(
            "full",
            HOSTED_FULL_COPY_UNAVAILABLE,
        ))
    }

    /// Whether the store has a live writer and whether it is locked.
    async fn cleanup_context(&self, _record: &StoreRecord) -> (bool, bool) {
        (true, false)
    }
    /// A restore of the store no longer waits: takes back a park a close of it asked for
    /// (a close with no answer), so that a park that then fails leaves nothing that stops
    /// the container with its unsaved changes later. Nothing locally.
    async fn restore_ended(&self, store: StoreId) {
        let _ = store;
    }
}

/// The routes that name a store. Each states its least role in the role table.
pub(crate) fn routes(edge: EdgeState) -> Router {
    Router::new()
        .route(
            "/v1/stores/{id}/snapshots",
            get(list_snapshots).post(snapshot_now),
        )
        .route(
            "/v1/stores/{id}/snapshots/{snapshotId}",
            patch(update_snapshot).delete(delete_snapshot),
        )
        .route(
            "/v1/stores/{id}/restore",
            get(get_restore).post(restore).delete(cancel_restore),
        )
        .route("/v1/stores/{id}/restore/undo", post(undo_restore))
        .with_state(edge)
}

/// The same routes for the store the credential selects (`access::SELECTED_HERE`), behind
/// the store routes' check.
pub(crate) fn selected_routes(edge: EdgeState) -> Router {
    Router::new()
        .route(
            "/v1/snapshots",
            get(list_selected).post(snapshot_now_selected),
        )
        .route(
            "/v1/snapshots/{snapshotId}",
            patch(update_selected).delete(delete_selected),
        )
        .route(
            "/v1/restore",
            get(get_restore_selected)
                .post(restore_selected)
                .delete(cancel_selected),
        )
        .route("/v1/restore/undo", post(undo_selected))
        .with_state(edge)
}

type Answer = Result<Response, ApiError>;
type Edge = State<EdgeState>;

fn json<T: Serialize>(status: StatusCode, value: &T) -> Answer {
    let body = serde_json::to_vec(value).map_err(|_| ApiError::internal())?;
    let mut r = (status, body).into_response();
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Ok(r)
}

// The shapes.

/// `GET /v1/stores/{id}/snapshots`.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = SnapshotList)]
#[ts(rename = "SnapshotList")]
pub(crate) struct SnapshotList {
    /// Newest first: every restore point retained for a reason of its own.
    items: Vec<SnapshotView>,
    /// Per hour, the points retained only because a later point is built on them; `?hour=`
    /// lists them.
    folded: Vec<FoldedHour>,
    /// The forget whose clean-up comes first, while one waits.
    pending_forget: Option<PendingForget>,
    forget_cleanup: ForgetCleanup,
    /// The store's last restore.
    restore: Option<RestoreView>,
    limits: SnapshotLimits,
    /// The number of people affected by a restore, for a shared app only.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    people: Option<u64>,
}

/// When older snapshots go after a forget, and whether the work is delayed.
#[derive(Debug, Default, Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct ForgetCleanup {
    pending: bool,
    removes_older_at: Option<Timestamp>,
    overdue: bool,
    /// `upload_budget`, `storage_unavailable`, `store_locked`, `waiting_for_store` or `unknown`.
    reason: Option<&'static str>,
}

pub async fn forget_cleanup(
    edge: &EdgeState,
    record: &StoreRecord,
    now: i64,
    live: bool,
    locked: bool,
) -> Result<ForgetCleanup, ApiError> {
    let mut pending = false;
    let mut armed_at = None;
    for purge in record.pending_purges.iter().filter(|p| !p.due_by(now)) {
        pending = true;
        if let Some(at) = purge.due_ms {
            armed_at = Some(armed_at.map_or(at, |current: i64| current.min(at)));
        }
    }
    let wait = if record.rebase.is_some_and(|w| w.overdue(now)) {
        edge.inner()
            .stores
            .snapshot_cleanup(record)
            .await
            .map_err(state_error)?
            .wait(record)
    } else {
        None
    };
    Ok(ForgetCleanup {
        pending,
        removes_older_at: armed_at
            .filter(|_| record.rebase.is_none())
            .map(Timestamp::from_millis),
        overdue: wait.is_some(),
        reason: wait.map(|w| w.cleanup_reason(live, locked).as_str()),
    })
}

/// A count of folded points.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FoldedHour {
    hour: Timestamp,
    count: u64,
}

/// A forget whose older snapshots are not removed yet.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingForget {
    /// When the forget's snapshot was written.
    at: Option<Timestamp>,
    /// When the snapshots from before it are removed, kept ones too.
    removes_older_at: Timestamp,
    /// `removesOlderAt` is an estimate.
    estimated: bool,
}

/// How many manual and kept snapshots the store holds, and may.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotLimits {
    manual: u64,
    manual_max: u64,
    kept: u64,
    kept_max: u64,
}

/// Someone who made, kept or asked for something.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WhoView {
    /// `user`, `server_admin`, `key`, `local`, `removed_user` or `set`.
    kind: &'static str,
    name: Option<String>,
}

/// How a point is stored.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StorageView {
    /// `full` or `changes`.
    kind: &'static str,
    size_bytes: u64,
    /// The file it is built on.
    based_on: Option<String>,
}

/// One snapshot of a store.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = Snapshot)]
#[ts(rename = "Snapshot")]
pub(crate) struct SnapshotView {
    /// `<generation>-<sequence>`.
    id: String,
    store_id: StoreId,
    /// Its own name, or the default, `<Kind>, YYYY-MM-DD HH:MM UTC`.
    name: String,
    name_is_default: bool,
    note: Option<String>,
    /// `automatic`, `manual` or `before_restore`.
    kind: &'static str,
    taken_at: Timestamp,
    marked_at: Option<Timestamp>,
    /// The bytes needed to restore it.
    restore_bytes: u64,
    /// Someone keeps it until they stop.
    kept: bool,
    /// The caller can release an independent keep. Set holds are managed through their set.
    can_release_keep: bool,
    /// Whether this release request removed an independent keep.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    released_keep: Option<bool>,
    kept_by: Option<WhoView>,
    kept_at: Option<Timestamp>,
    /// Kept, and once the caller stops keeping it nothing else holds it: it is then removed
    /// 24 hours later.
    release_removes: bool,
    /// Who made a manual snapshot.
    created_by: Option<WhoView>,
    /// The snapshot sets it is part of.
    set_ids: Vec<Uuid>,
    /// `latest`, `kept`, `until`, `thinning` or `removing`.
    stays: &'static str,
    /// For `until`, `thinning` (the latest it stays) and `removing`; `null` for a point that
    /// may thin out at any time, and one removed at the next clean-up.
    stays_until: Option<Timestamp>,
    /// For `removing`: `forget`, `deleted`, `released` (nothing held it once it was
    /// released), or `expired` (nothing holds it).
    remove_because: Option<&'static str>,
    /// It is from before a forget, so it holds forgotten memories.
    holds_forgotten: bool,
    /// Why thinning retains it: `newest`, `restore`, `pinned`, `deleted`, `undo`, `manual`,
    /// `before_restore`, `last_hour`, `hourly`, `daily`, `chain`, `waiting`.
    retained_because: Vec<String>,
    /// Only in the answer to Snapshot now: false when nothing had changed since it.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    created: Option<bool>,
    storage: StorageView,
}

/// What a restore covers.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScopeView {
    /// `store`.
    kind: &'static str,
    id: StoreId,
}

/// What a restore goes back to.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestoreTarget {
    snapshot: String,
}

/// The counts of a restore.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestoreTotals {
    stores: u64,
    restored: u64,
    waiting: u64,
    unchanged: u64,
    skipped: u64,
    failed: u64,
}

/// The snapshot one store goes back to.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestorePick {
    id: String,
    taken_at: Option<Timestamp>,
}

/// One store of a restore.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestoreStore {
    store_id: StoreId,
    name: String,
    snapshot: RestorePick,
    state: &'static str,
    reason: Option<String>,
}

/// A restore.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = Restore)]
#[ts(rename = "Restore")]
pub(crate) struct RestoreView {
    /// `null` for a dry run.
    id: Option<Uuid>,
    scope: ScopeView,
    target: RestoreTarget,
    dry_run: bool,
    /// `waiting`, `running`, `done`, `failed`, `cancelled`, `expired` or `undone`.
    state: &'static str,
    /// For `failed`: `snapshot_unreadable`, `snapshot_missing`, `out_of_memory`,
    /// `format_too_new`, `key_unavailable`, `forgot_meanwhile` or `unknown`.
    reason: Option<String>,
    requested_by: WhoView,
    requested_at: Timestamp,
    finished_at: Option<Timestamp>,
    /// The snapshot that undoes it, once done.
    before: Option<String>,
    /// The restore it undoes.
    undoes: Option<Uuid>,
    brings_back_forgotten: bool,
    totals: RestoreTotals,
    stores: Vec<RestoreStore>,
}

/// The body of Snapshot now.
#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields)]
#[schema(as = CreateSnapshot)]
#[ts(rename = "CreateSnapshot")]
pub(crate) struct SnapshotNow {
    #[ts(optional)]
    name: Option<String>,
    #[ts(optional)]
    note: Option<String>,
    /// Also keep it.
    #[ts(optional)]
    keep: Option<bool>,
    /// On a local install, save a full copy.
    #[ts(optional)]
    full: Option<bool>,
}

fn snapshot_verb(edge: &EdgeState, full: Option<bool>) -> Result<StoreVerb, ApiError> {
    if full != Some(true) {
        return Ok(StoreVerb::Save);
    }
    if edge.inner().config.role != Role::Local {
        return Err(ApiError::invalid_argument(
            "full",
            HOSTED_FULL_COPY_UNAVAILABLE,
        ));
    }
    Ok(StoreVerb::Compact)
}

/// A field that may be sent as `null` (back to the default) or left out (unchanged).
fn sent<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// The body of `PATCH /v1/stores/{id}/snapshots/{snapshotId}`.
#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields)]
#[schema(as = UpdateSnapshot)]
#[ts(rename = "UpdateSnapshot")]
pub(crate) struct UpdateSnapshot {
    /// `null` goes back to the default name.
    #[serde(default, deserialize_with = "sent")]
    #[schema(value_type = Option<String>)]
    #[ts(optional)]
    name: Option<Option<String>>,
    /// `null` removes the note.
    #[serde(default, deserialize_with = "sent")]
    #[schema(value_type = Option<String>)]
    #[ts(optional)]
    note: Option<Option<String>>,
    #[ts(optional)]
    kept: Option<bool>,
    /// `false` undoes a delete.
    #[ts(optional)]
    deleted: Option<bool>,
}

/// The body of `POST /v1/stores/{id}/restore`: a snapshot, or the newest one at or before
/// a time.
#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[schema(as = RestoreRequest)]
#[ts(rename = "RestoreRequest")]
pub(crate) struct RestoreRequest {
    #[ts(optional)]
    snapshot: Option<String>,
    #[ts(optional)]
    at: Option<Timestamp>,
    /// Answer the pick without restoring.
    #[ts(optional)]
    dry_run: Option<bool>,
    /// A person confirms that memories forgotten since come back.
    #[ts(optional)]
    undo_forgets: Option<bool>,
}

/// The body of `POST /v1/stores/{id}/restore/undo`.
#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[schema(as = UndoRestore)]
#[ts(rename = "UndoRestore")]
pub(crate) struct UndoRestore {
    /// The restore to undo: the store's last one, done.
    restore: Uuid,
    #[ts(optional)]
    undo_forgets: Option<bool>,
}

// The errors.

fn conflict(message: &str) -> ApiError {
    ApiError::new(Code::Conflict, message)
}

fn snapshot_limit(message: impl Into<String>) -> ApiError {
    ApiError::new(Code::ResourceExhausted, message).with_reason("snapshot_limit")
}

fn marks_full(_: MarksFull) -> ApiError {
    snapshot_limit(
        "This store holds as many marked snapshots as it can. Delete one or stop keeping one first.",
    )
}

fn snapshot_gone() -> ApiError {
    conflict("That snapshot was just removed.").with_reason("snapshot_gone")
}

fn no_snapshot() -> ApiError {
    ApiError::not_found("No such snapshot")
}

fn begin_refused(why: BeginRefused) -> ApiError {
    match why {
        BeginRefused::Deleted => conflict("Undo the deletion first."),
        BeginRefused::RateLimited { retry_after_ms } => ApiError::new(
            Code::RateLimited,
            "A store is restored at most once in 5 minutes and 6 times an hour.",
        )
        .with_retry_after(seconds(retry_after_ms)),
        BeginRefused::PersonNeeded => {
            ApiError::permission_denied("Only a person can bring back forgotten memories.")
        }
        BeginRefused::NotAnUndo => conflict("Only the store's last finished restore can be undone."),
        BeginRefused::Refused(RestoreRefused::Waiting) => {
            conflict("A restore of this store is not finished yet.")
                .with_reason("restore_in_progress")
        }
        BeginRefused::Refused(RestoreRefused::BelowFloor) => conflict(
            "This snapshot is older than a forget made more than a day ago and is being removed.",
        )
        .with_reason("below_floor"),
        BeginRefused::Refused(RestoreRefused::Evicted) => snapshot_gone(),
        BeginRefused::Refused(RestoreRefused::UndoesForgets) => conflict(
            "This snapshot is from before a forget. Restoring it brings the forgotten memories back.",
        )
        .with_reason("would_undo_forget"),
    }
}

/// Whole seconds, rounded up, at least 1.
fn seconds(ms: i64) -> u32 {
    u32::try_from(ms.saturating_add(999) / 1000)
        .unwrap_or(u32::MAX)
        .max(1)
}

/// An error of a record update: the route's own, or the database's.
struct Refused(ApiError);

enum MarkRefused {
    Api(ApiError),
    StaleListing,
}

impl From<StateError> for MarkRefused {
    fn from(e: StateError) -> Self {
        Self::Api(state_error(e))
    }
}

impl From<ApiError> for MarkRefused {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

impl From<StateError> for Refused {
    fn from(e: StateError) -> Self {
        Self(state_error(e))
    }
}

impl From<ApiError> for Refused {
    fn from(e: ApiError) -> Self {
        Self(e)
    }
}

// The checks.

/// On a local install, a cookie session from the public address may look and nothing else.
fn owner_only(edge: &EdgeState, c: &Caller) -> Result<(), ApiError> {
    if edge.inner().config.role == Role::Local && matches!(c.credential, Credential::Cookie(..)) {
        return Err(ApiError::permission_denied(
            "Snapshots are managed on the machine that runs Knoggin. Run knoggin open there.",
        ));
    }
    Ok(())
}

/// What a route does to a store's snapshots, for who may.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    /// See the list and the last restore: a viewer, any key, an access token.
    Look,
    /// Snapshot now: an app admin, a key with `memory:write`, an access token.
    Take,
    /// Rename, keep, delete, restore, cancel, undo: an app admin, a key with
    /// `snapshots:manage`.
    Manage,
}

impl Act {
    fn check_credential(self, c: &Caller) -> Result<(), ApiError> {
        let may = match (&c.credential, self) {
            (_, Self::Look) => true,
            (Credential::ApiKey(k, _), act) => {
                let has = |p| k.value.permissions.contains(&p);
                has(Permission::Write) && (act != Self::Manage || has(Permission::ManageSnapshots))
            }
            (Credential::Oauth(_), Self::Manage) => false,
            _ => true,
        };
        if may {
            return Ok(());
        }
        let what = if self == Self::Take {
            "take snapshots"
        } else {
            "change snapshots or restore"
        };
        Err(ApiError::permission_denied(format!(
            "This credential cannot {what}."
        )))
    }
}

/// Who acts on a store's snapshots, and the store.
struct Acting {
    store: Versioned<StoreRecord>,
    /// Who keeps what this caller keeps.
    keeper: KeeperId,
    /// A server admin with no role in the store.
    operator: bool,
    /// The caller can manage snapshots, even when the current request only lists them.
    can_manage: bool,
    /// Who asks for a restore.
    actor: Actor,
    /// A person: signed in, or the local owner. Never a key or an access token.
    person: bool,
    /// The caller may see names of whole-server sets.
    may_name_server_sets: bool,
    /// The user the caller acts as.
    user: UserId,
}

impl Acting {
    /// An entry of "Changes to this app" of `action` by this caller, now: by the key for a
    /// key, by the person for anyone else, marked as a server admin's for an operator.
    fn event(
        &self,
        edge: &EdgeState,
        action: AppAction,
        detail: Option<serde_json::Value>,
    ) -> AppEvent {
        let (actor, actor_key) = match self.actor {
            Actor::Key(k) => (None, Some(k)),
            _ => (Some(self.user), None),
        };
        AppEvent {
            actor,
            actor_key,
            as_server_admin: self.operator,
            ..edge.event_by(None, action, None, detail)
        }
    }

    fn keeper(&self, now: i64) -> Keeper {
        Keeper {
            by: self.keeper,
            operator: self.operator,
            at_ms: now,
            until_ms: None,
            request_id: Some(Uuid::now_v7()),
        }
    }

    /// Names and notes are for those who can read the store.
    fn may_name(&self, asked: bool) -> Result<(), ApiError> {
        if asked && self.operator {
            return Err(ApiError::permission_denied(
                "Names and notes are set by the people of the store.",
            ));
        }
        Ok(())
    }
}

/// Only a person may send `undoForgets`.
fn may_undo_forgets(c: &Caller, asked: Option<bool>) -> Result<(), ApiError> {
    if asked == Some(true) && matches!(c.credential, Credential::ApiKey(..) | Credential::Oauth(_))
    {
        return Err(ApiError::permission_denied(concat!(
            "To bring back forgotten memories, sign in to the web UI or use ",
            "knoggin restore --undo-forgets as the local owner."
        )));
    }
    Ok(())
}

impl EdgeState {
    /// The store `id` and who acts on it for `act`, after the checks of the route.
    async fn acting(&self, c: &Caller, id: StoreId, act: Act) -> Result<Acting, ApiError> {
        act.check_credential(c)?;
        let least = match act {
            Act::Look => StoreRole::Viewer,
            Act::Take | Act::Manage => StoreRole::Admin,
        };
        let (mut store, role, operator) = self.access_as(c, id, least).await?;
        if act != Act::Look {
            owner_only(self, c)?;
        }
        let user = c.user.value.id;
        let local = self.inner().config.role == Role::Local;
        let (keeper, actor, person) = match &c.credential {
            Credential::ApiKey(k, _) => (KeeperId::Key(k.value.id), Actor::Key(k.value.id), false),
            Credential::Oauth(_) => (KeeperId::User(user), Actor::User(user), false),
            _ if local => (KeeperId::Local, Actor::Local, true),
            _ => (KeeperId::User(user), Actor::User(user), true),
        };
        self.inner()
            .stores
            .load_snapshot_refusals(&mut store.value)
            .await
            .map_err(state_error)?;
        Ok(Acting {
            operator,
            store,
            can_manage: (role >= StoreRole::Admin || c.server_admin_route)
                && Act::Manage.check_credential(c).is_ok()
                && owner_only(self, c).is_ok(),
            may_name_server_sets: person && c.is_admin,
            keeper,
            actor,
            person,
            user,
        })
    }
}

fn store_id(text: &str) -> Result<StoreId, ApiError> {
    Uuid::parse_str(text)
        .map(StoreId::from_uuid)
        .map_err(|_| ApiError::invalid_argument("id", "the ID must be a UUID"))
}

fn snapshot_name(text: &str) -> Result<SnapshotName, ApiError> {
    text.parse()
        .map_err(|_| ApiError::invalid_argument("snapshotId", "not a snapshot ID"))
}

/// A name of 1 to 64 characters, or a note of up to 500, with no control characters (a
/// note may hold line breaks and tabs).
fn checked_text(field: &str, text: &str) -> Result<String, ApiError> {
    let text = text.trim();
    let count = text.chars().count();
    let (fits, allowed): (bool, &[char]) = match field {
        "note" => (count <= NOTE_CHARS, &['\n', '\t']),
        _ => ((1..=64).contains(&count), &[]),
    };
    if !fits {
        return Err(ApiError::invalid_argument(
            field,
            match field {
                "note" => "note must be at most 500 characters".to_owned(),
                _ => format!("{field} must be 1 to 64 characters"),
            },
        ));
    }
    if text
        .chars()
        .any(|c| c.is_control() && !allowed.contains(&c))
    {
        return Err(ApiError::invalid_argument(
            field,
            format!("{field} may not hold control characters"),
        ));
    }
    Ok(text.to_owned())
}

impl EdgeState {
    /// The place the process set, else `not_found` as for a route it does not serve.
    pub(super) fn place(&self) -> Result<Arc<dyn SnapshotPlace>, ApiError> {
        self.inner()
            .snapshots
            .get()
            .cloned()
            .ok_or_else(|| ApiError::not_found("No such route"))
    }

    /// Sets where this process keeps snapshots, the first time only.
    pub fn set_snapshot_place(&self, place: Arc<dyn SnapshotPlace>) {
        let _ = self.inner().snapshots.set(place);
    }

    /// The store's record as it is now: listing the files may have written it.
    async fn reread(&self, record: &StoreRecord) -> Result<StoreRecord, ApiError> {
        self.inner()
            .stores
            .get_of(record.user_id, record.id)
            .await
            .map_err(state_error)?
            .map(|r| r.value)
            .ok_or_else(|| ApiError::not_found("No such store"))
    }

    fn retention_ms(&self) -> i64 {
        i64::from(self.inner().config.retention_days).saturating_mul(MILLIS_PER_DAY)
    }

    /// Writes `decide` into the store's record, with the entries of "Changes to this app"
    /// that `events` finds between the record as read and as decided in the same write.
    async fn change_noted<R>(
        &self,
        record: &StoreRecord,
        events: impl Fn(&StoreRecord, &StoreRecord) -> Vec<AppEvent>,
        decide: impl FnMut(&mut StoreRecord) -> Result<R, Refused>,
    ) -> Result<(R, Versioned<StoreRecord>), ApiError> {
        self.change_noted_with(record, events, decide, |_, _| Ok(Vec::new()))
            .await
    }

    async fn change_noted_with<R>(
        &self,
        record: &StoreRecord,
        events: impl Fn(&StoreRecord, &StoreRecord) -> Vec<AppEvent>,
        decide: impl FnMut(&mut StoreRecord) -> Result<R, Refused>,
        extra: impl Fn(
            &Versioned<StoreRecord>,
            &StoreRecord,
        ) -> Result<Vec<knoggin_state::Write>, StateError>,
    ) -> Result<(R, Versioned<StoreRecord>), ApiError> {
        let noted = Mutex::new(Vec::new());
        let note = self.noting_with(&noted, events);
        let done = self
            .inner()
            .stores
            .update_with(record.user_id, record.id, decide, move |old, new| {
                let mut writes = note(old, new)?;
                writes.extend(extra(old, new)?);
                Ok(writes)
            })
            .await
            .map_err(|r: Refused| r.0)?;
        audit_noted(record.id, noted);
        Ok(done)
    }

    /// Finishes an already-authorized operation, even if the app moved after it began.
    /// Each write still checks the resolved owner and both record and ownership versions.
    async fn finish_change<R>(
        &self,
        id: StoreId,
        events: impl Fn(&StoreRecord, &StoreRecord) -> Vec<AppEvent>,
        mut decide: impl FnMut(&mut StoreRecord) -> Result<R, StateError>,
    ) -> Result<Option<R>, ApiError> {
        let stores = &self.inner().stores;
        let noted = Mutex::new(Vec::new());
        for _ in 0..5 {
            let Some(store) = stores.get(id).await.map_err(state_error)? else {
                return Ok(None);
            };
            match stores
                .update_with(
                    store.value.user_id,
                    id,
                    &mut decide,
                    self.noting_with(&noted, &events),
                )
                .await
            {
                Ok((result, _)) => {
                    audit_noted(id, noted);
                    return Ok(Some(result));
                }
                // A move can remove this partition item or invalidate the ownership
                // version even if the app has since returned to this same owner.
                Err(StateError::NotFound | StateError::Unavailable(_)) => {}
                Err(e) => return Err(state_error(e)),
            }
        }
        Err(ApiError::unavailable(1))
    }
}

/// The entries a change of the marks on snapshot `name` makes, by `by` (none: the system,
/// undoing a keep the request could not finish): a new keeper is a keep, a keeper gone a
/// release; a delete and its undo. Timed set holds are not permanent keeps.
fn mark_events(
    edge: &EdgeState,
    by: Option<&Acting>,
    name: SnapshotName,
    old: &StoreRecord,
    new: &StoreRecord,
) -> Vec<AppEvent> {
    let at = Newest::from(name);
    let mark = |r: &StoreRecord| r.marks.iter().find(|m| m.name == at).cloned();
    let (old, new) = (mark(old), mark(new));
    let keepers = |m: &Option<Mark>| -> Vec<KeeperId> {
        m.iter()
            .flat_map(|m| &m.keepers)
            .filter(|k| keeps(k))
            .map(|k| k.by)
            .collect()
    };
    let deleted = |m: &Option<Mark>| {
        m.as_ref()
            .is_some_and(|m| m.delete_due_ms.is_some() && !m.released)
    };
    let (before, after) = (keepers(&old), keepers(&new));
    let mut actions = Vec::new();
    if after.iter().any(|k| !before.contains(k)) {
        actions.push(AppAction::SnapshotKept);
    }
    if before.iter().any(|k| !after.contains(k)) {
        actions.push(AppAction::SnapshotReleased);
    }
    match (deleted(&old), deleted(&new)) {
        (false, true) => actions.push(AppAction::SnapshotDeleted),
        (true, false) => actions.push(AppAction::SnapshotUndeleted),
        _ => {}
    }
    let detail = json!({ "snapshot": name.to_string() });
    actions
        .into_iter()
        .map(|action| match by {
            Some(a) => a.event(edge, action, Some(detail.clone())),
            None => edge.event_by(None, action, None, Some(detail.clone())),
        })
        .collect()
}

/// The label `thin` gives each of `files` under the record at `now`.
fn labels(
    record: &StoreRecord,
    files: &[SnapshotObject],
    retention_days: u32,
    now: i64,
) -> Vec<Option<RetainedBecause>> {
    record.thin_snapshots(files, retention_days, Timestamp::from_millis(now))
}

/// A caller allowed to stop keeping `at` releases their own hold and all independent
/// person holds, including those of former members. Sets and other operators retain their holds.
fn released_with(record: &StoreRecord, at: Newest, by: KeeperId) -> Vec<KeeperId> {
    record
        .marks
        .iter()
        .filter(|m| m.name == at)
        .flat_map(|m| &m.keepers)
        .filter(|k| keeps(k) && (k.by == by || (!k.operator && matches!(k.by, KeeperId::User(_)))))
        .map(|k| k.by)
        .collect()
}

/// Whether thinning holds `files[i]` no more after removing these keepers: stopping then
/// removes it 24 hours later.
fn unheld_after_release(
    record: &StoreRecord,
    files: &[SnapshotObject],
    i: usize,
    release: &[KeeperId],
    retention_days: u32,
    now: i64,
) -> bool {
    let mut r = record.clone();
    let at = Newest::from(files[i].name);
    for k in release {
        r.release(at, *k, now);
    }
    labels(&r, files, retention_days, now)[i].is_none()
}

/// When purge `p` removes what is older: its due time, else, before its full copy, an
/// estimate from `at`, the forget's snapshot (10 minutes, 24 hours, rounded up to the hour).
fn purge_due(p: &PendingPurge, at: Option<Timestamp>, now: i64) -> i64 {
    p.due_ms.unwrap_or_else(|| {
        let t = at.map_or(now, Timestamp::millis) + 10 * 60_000 + UNDO_WINDOW_MS;
        (t + HOUR_MS - 1).div_euclid(HOUR_MS) * HOUR_MS
    })
}

/// The bytes needed to restore `name`: its file and the files it is built on.
fn restore_bytes(files: &[SnapshotObject], name: SnapshotName) -> u64 {
    let mut total = 0u64;
    let mut at = Some(name);
    while let Some(n) = at {
        let Some(o) = files.iter().find(|o| o.name == n) else {
            break;
        };
        total = total.saturating_add(o.size_bytes);
        at = o.prev.filter(|p| *p < n);
    }
    total
}

/// The keepers of `m` that still keep it at `now`.
fn live(m: &Mark, now: i64) -> impl Iterator<Item = &Keeper> {
    m.keepers.iter().filter(move |k| k.live_at(now))
}

/// A keeper that holds the snapshot until released.
fn keeps(k: &Keeper) -> bool {
    k.until_ms.is_none()
}

/// The snapshots people and keys keep (an operator's keeps count against nobody).
fn kept_count(r: &StoreRecord, now: i64) -> usize {
    r.marks
        .iter()
        .filter(|m| {
            m.keepers
                .iter()
                .any(|k| keeps(k) && !k.operator && k.live_at(now))
        })
        .count()
}

/// Manual snapshots inside their time that nobody keeps.
fn manual(r: &StoreRecord, now: i64) -> impl Iterator<Item = &Mark> {
    r.marks
        .iter()
        .filter(move |m| m.kind == MarkKind::Manual && m.keep_until_ms.is_some_and(|t| now < t))
        .filter(|m| !m.keepers.iter().any(keeps))
}

fn manual_count(r: &StoreRecord, now: i64) -> usize {
    manual(r, now).count()
}

/// Makes room for one more manual snapshot by a key or an access token: past
/// `KEY_MANUAL_PER_STORE` of theirs, the oldest of theirs goes back to an ordinary
/// snapshot (it thins like an automatic one). A person's manual snapshot is never replaced.
fn replace_key_made(r: &mut StoreRecord, now: i64) {
    let theirs: Vec<Newest> = manual(r, now)
        .filter(|m| m.by_key)
        .map(|m| m.name)
        .collect();
    if theirs.len() < KEY_MANUAL_PER_STORE {
        return;
    }
    let oldest = r
        .marks
        .iter()
        .filter(|m| theirs.contains(&m.name))
        .min_by_key(|m| (m.marked_ms, m.name))
        .map(|m| m.name);
    if let Some(m) = r.marks.iter_mut().find(|m| Some(m.name) == oldest) {
        m.kind = MarkKind::Auto;
        m.keep_until_ms = None;
        m.by_key = false;
    }
    r.drop_spent_marks(now);
}

/// The previous keep by this actor, if replaced.
struct KeepChange {
    previous: Option<ReplacedKeep>,
}

/// `keeper` keeps `name`, within the store's limit of kept snapshots, which counts only
/// marks that still protect something. A delete marker in its undo window is taken back.
fn keep_in(
    r: &mut StoreRecord,
    name: Newest,
    keeper: Keeper,
    files: &[SnapshotObject],
    max: u32,
    now: i64,
) -> Result<KeepChange, MarkRefused> {
    r.drop_spent_marks(now);
    let mark = r.marks.iter().find(|m| m.name == name);
    let already = mark.is_some_and(|m| m.keepers.iter().any(|k| keeps(k) && !k.operator));
    if !already && !keeper.operator && kept_count(r, now) >= max as usize {
        return Err(snapshot_limit(format!(
            "This store already keeps {max} snapshots. Stop keeping one first."
        ))
        .into());
    }
    let previous = mark.and_then(|m| m.keep_for_undo(keeper.by));
    let used = r.kept_bytes;
    r.keep(name, keeper, 0, now).map_err(marks_full)?;
    // An operator can replace an owner keeper of the same set, leaving its shared
    // bytes charged to other kept points.
    if !keeper.operator || r.kept_bytes < used {
        r.recount_kept(files, now)
            .ok_or(MarkRefused::StaleListing)?;
    }
    Ok(KeepChange { previous })
}

/// Decides with a listing that covers the committed point and every charged path. A
/// commit may advance the record during the listing or the conditional write, in which
/// case one fresh listing is tried before giving up.
async fn change_with_listing<R>(
    edge: &EdgeState,
    record: &StoreRecord,
    place: &dyn SnapshotPlace,
    check_allowance: bool,
    events: impl Fn(&StoreRecord, &StoreRecord) -> Vec<AppEvent>,
    guards: &[knoggin_state::Write],
    mut decide: impl FnMut(&mut StoreRecord, &[SnapshotObject]) -> Result<R, MarkRefused>,
) -> Result<(R, Versioned<StoreRecord>, Vec<SnapshotObject>), ApiError> {
    let config = &edge.inner().config;
    for _ in 0..2 {
        let listed_at = edge.now();
        let files = place.files(record.id).await?;
        let mut missing = Vec::new();
        for name in record.missing_delete_marks(&files, listed_at) {
            if let Ok(false) = place.snapshot_exists(record.id, name).await {
                missing.push(name);
            }
        }
        let paths = restore_files(&files);
        let noted = Mutex::new(Vec::new());
        let note = edge.noting_with(&noted, &events);
        let result = edge
            .inner()
            .stores
            .update_with_allowance(
                record.user_id,
                record.id,
                |r| {
                    if r.newest
                        .and_then(Newest::name)
                        .is_some_and(|n| path(&paths, n).is_none())
                    {
                        return Err(MarkRefused::StaleListing);
                    }
                    r.drop_confirmed_delete_marks(&missing, listed_at);
                    r.drop_expired_set_keepers(listed_at);
                    decide(r, &files)
                },
                move |old, new| {
                    let mut writes = note(old, new)?;
                    writes.extend_from_slice(guards);
                    Ok(writes)
                },
                |old, new| {
                    if !check_allowance || new.kept_bytes <= old.kept_bytes {
                        return None;
                    }
                    let limit = match new.account() {
                        Account::Owner(_) => config.stored_bytes_per_user,
                        Account::SharedApp(_) => config.stored_bytes_per_shared_app,
                    }?;
                    Some((
                        limit,
                        ApiError::new(Code::ResourceExhausted, "No room to keep this snapshot.")
                            .with_reason(crate::error::QUOTA)
                            .into(),
                    ))
                },
            )
            .await;
        match result {
            Ok((value, after)) => {
                audit_noted(record.id, noted);
                return Ok((value, after, files));
            }
            Err(MarkRefused::Api(error)) => return Err(error),
            Err(MarkRefused::StaleListing) => {}
        }
    }
    Err(ApiError::unavailable(2))
}

/// The thinning pass may have removed the kept path based on the earlier record. Undo
/// this request's keep when a post-write listing confirms it is gone.
async fn check_kept_path(
    edge: &EdgeState,
    place: &dyn SnapshotPlace,
    after: &StoreRecord,
    name: SnapshotName,
    keeper: Keeper,
    change: KeepChange,
    admitted: &[SnapshotObject],
) -> Result<(), ApiError> {
    let now = edge.now();
    let first = place.files(after.id).await;
    if first
        .as_ref()
        .is_ok_and(|files| complete_restore_point(after, &restore_files(files), name, now))
    {
        return Ok(());
    }
    let current = place.files(after.id).await;
    let paths = restore_files(current.as_deref().unwrap_or_default());
    if complete_restore_point(after, &paths, name, now) {
        return Ok(());
    }
    if let Some(error) = current.as_ref().err().or_else(|| first.as_ref().err()) {
        // With a failed listing, check the admitted path's files individually before
        // undoing the keep. An inconclusive lookup leaves the approved request in place.
        let admitted_path = path(&restore_files(admitted), name).ok_or_else(|| error.clone())?;
        let mut missing = false;
        for file in admitted_path {
            if !place.snapshot_exists(after.id, file.name).await? {
                missing = true;
                break;
            }
        }
        if !missing {
            return Ok(());
        }
    }
    // Use earlier metadata to account for surviving keeps even if the refreshed
    // listing omitted their immutable objects.
    let mut known = current.unwrap_or_default();
    let mut seen: std::collections::BTreeSet<_> = known.iter().map(|o| o.name).collect();
    known.extend(
        first
            .into_iter()
            .flatten()
            .chain(admitted.iter().copied())
            .filter(|o| seen.insert(o.name)),
    );
    let at = Newest::from(name);
    let present = edge
        .finish_change(
            after.id,
            |old, new| mark_events(edge, None, name, old, new),
            |r| {
                if complete_restore_point(r, &paths, name, now) {
                    return Ok(true);
                }
                if r.marks
                    .iter()
                    .any(|m| m.name == at && m.keepers.contains(&keeper))
                {
                    r.undo_keep(at, keeper, change.previous, now);
                    r.recount_kept(&known, now)
                        .ok_or_else(|| StateError::Unavailable("a kept path is missing".into()))?;
                }
                Ok(false)
            },
        )
        .await?;
    if present == Some(true) {
        Ok(())
    } else {
        Err(snapshot_gone())
    }
}

// The views.

fn kind_text(kind: MarkKind) -> (&'static str, &'static str) {
    match kind {
        MarkKind::Auto => ("automatic", "Automatic"),
        MarkKind::Manual => ("manual", "Manual"),
        MarkKind::BeforeRestore => ("before_restore", "Before restore"),
    }
}

fn who_kept(k: &Keeper, sets: &BTreeMap<Uuid, String>) -> WhoView {
    if let KeeperId::Set(id) = k.by {
        return WhoView {
            kind: "set",
            name: sets.get(&id).cloned(),
        };
    }
    let kind = match k.by {
        _ if k.operator => "server_admin",
        KeeperId::User(_) => "user",
        KeeperId::Key(_) => "key",
        KeeperId::Set(_) => "set",
        KeeperId::Local => "local",
    };
    WhoView { kind, name: None }
}

fn who_asked(record: &StoreRecord, a: Actor) -> WhoView {
    let kind = match a {
        // A server admin who restored someone else's store.
        Actor::User(u) if u != record.user_id => "server_admin",
        Actor::User(_) => "user",
        Actor::Key(_) => "key",
        Actor::Local => "local",
        Actor::Operator => "server_admin",
    };
    WhoView { kind, name: None }
}

fn state_text(s: RestoreState) -> &'static str {
    match s {
        RestoreState::Waiting => "waiting",
        RestoreState::Running => "running",
        RestoreState::Done => "done",
        RestoreState::Failed => "failed",
        RestoreState::Cancelled => "cancelled",
        RestoreState::Expired => "expired",
        RestoreState::Undone => "undone",
    }
}

/// `stays`, `staysUntil` and `removeBecause` of a snapshot that neither the forget rules, a
/// delete marker, a keep nor its own keep-until time holds, from the label `thin` gave it.
/// A window point stays at most until the last window it is in ends (a point counts at
/// `now` at the latest); a point held only by a later point, a restore, or while its full
/// copy is missing has no time of its own; an undo point goes with its forget's clean-up at
/// `forget_at`; a file no rule holds goes at the next pass.
fn thinning_stays(
    label: Option<RetainedBecause>,
    taken_ms: i64,
    now: i64,
    retention_ms: i64,
    forget_at: Option<i64>,
) -> (&'static str, Option<i64>, Option<&'static str>) {
    match label {
        Some(RetainedBecause::LastHour | RetainedBecause::Hourly | RetainedBecause::Daily) => {
            let t = taken_ms.min(now);
            let days_end = t
                .div_euclid(MILLIS_PER_DAY)
                .saturating_mul(MILLIS_PER_DAY)
                .saturating_add(retention_ms);
            let hours_end = t.saturating_add(24 * HOUR_MS);
            ("thinning", Some(days_end.max(hours_end)), None)
        }
        Some(RetainedBecause::Undo) => ("removing", forget_at, Some("forget")),
        Some(_) => ("thinning", None, None),
        None => ("removing", None, Some("expired")),
    }
}

/// What one listing shows of a store at `now`. A server admin with no role in the store
/// gets no names or notes: no texts.
async fn set_names(edge: &EdgeState, record: &StoreRecord, a: &Acting) -> BTreeMap<Uuid, String> {
    let scopes = SnapshotScopes::new(edge.inner().db.clone(), edge.inner().fields.clone());
    let mut names = BTreeMap::new();
    for keeper in record
        .marks
        .iter()
        .flat_map(|m| &m.keepers)
        .filter(|k| keeps(k))
    {
        let KeeperId::Set(id) = keeper.by else {
            continue;
        };
        if names.contains_key(&id) {
            continue;
        }
        let private = SnapshotScope::User(record.user_id);
        let from_private = scopes.set(private, id).await.ok().flatten();
        let set = match from_private {
            Some(set) => Some(set),
            None => scopes.set(SnapshotScope::Server, id).await.ok().flatten(),
        };
        if let Some(set) = set.map(|s| s.value) {
            let visible = match set.scope {
                SnapshotScope::Server => a.may_name_server_sets,
                SnapshotScope::User(owner) => a.person && a.user == owner && !a.operator,
            };
            let name = match set.name.filter(|_| visible) {
                Some(name) => name.expose().clone(),
                None => format!(
                    "All stores, {} UTC",
                    Timestamp::from_millis(set.at_ms)
                        .utc_minute()
                        .unwrap_or_default()
                ),
            };
            names.insert(id, name);
        }
    }
    names
}

struct Listing<'a> {
    edge: &'a EdgeState,
    record: &'a StoreRecord,
    files: &'a [SnapshotObject],
    labels: Vec<Option<RetainedBecause>>,
    texts: &'a [(SnapshotName, Versioned<SnapshotText>)],
    /// Who the caller keeps snapshots as.
    by: KeeperId,
    can_manage: bool,
    sets: BTreeMap<Uuid, String>,
    now: i64,
}

impl<'a> Listing<'a> {
    async fn new(
        edge: &'a EdgeState,
        record: &'a StoreRecord,
        files: &'a [SnapshotObject],
        texts: &'a [(SnapshotName, Versioned<SnapshotText>)],
        a: &Acting,
    ) -> Self {
        let now = edge.now();
        let labels = labels(record, files, edge.inner().config.retention_days, now);
        let sets = set_names(edge, record, a).await;
        Self {
            edge,
            record,
            files,
            labels,
            texts: if a.operator { &[] } else { texts },
            by: a.keeper,
            can_manage: a.can_manage,
            sets,
            now,
        }
    }

    /// When the forget whose clean-up removes `name` does so, armed or not.
    fn forget_at(&self, name: Newest) -> Option<i64> {
        self.record
            .pending_purges
            .iter()
            .filter(|p| !p.due_by(self.now) && name < p.below)
            .map(|p| purge_due(p, self.taken_at(p.first), self.now))
            .min()
    }

    /// When the snapshot `name` was written, if it is listed.
    fn taken_at(&self, name: Newest) -> Option<Timestamp> {
        name.name()
            .and_then(|n| self.files.iter().find(|o| o.name == n))
            .map(|o| o.last_modified)
    }

    fn label(&self, name: SnapshotName) -> Option<RetainedBecause> {
        self.files
            .iter()
            .position(|o| o.name == name)
            .and_then(|i| self.labels[i])
    }

    fn view(&self, o: &SnapshotObject) -> SnapshotView {
        let (record, now) = (self.record, self.now);
        let name = Newest::from(o.name);
        let label = self.label(o.name);
        let mark: Option<&Mark> = record.marks.iter().find(|m| m.name == name);
        let kind = mark.map_or(MarkKind::Auto, |m| m.kind);
        let (kind_word, kind_name) = kind_text(kind);
        let named_at = match (kind, mark) {
            (MarkKind::Auto, _) | (_, None) => o.last_modified,
            (_, Some(m)) => Timestamp::from_millis(m.marked_ms),
        };
        let text = self
            .texts
            .iter()
            .find(|(n, _)| *n == o.name)
            .map(|(_, t)| &t.value);
        let own_name = text
            .and_then(|t| t.name.as_ref())
            .map(|n| n.expose().clone());
        let keeper = mark.and_then(|m| {
            m.keepers
                .iter()
                .filter(|k| keeps(k) && k.live_at(now))
                .min_by_key(|k| (!matches!(k.by, KeeperId::Set(_)), k.at_ms))
        });
        let remove_at = (label != Some(RetainedBecause::Newest))
            .then(|| record.remove_at(name, now))
            .flatten();
        let (stays, until, because) = if label == Some(RetainedBecause::Newest) {
            ("latest", None, None)
        } else if let Some(t) = remove_at {
            ("removing", Some(t), Some("forget"))
        } else if let Some(m) = mark.filter(|m| m.delete_due_ms.is_some()) {
            let why = if m.released { "released" } else { "deleted" };
            ("removing", m.delete_due_ms, Some(why))
        } else if keeper.is_some() {
            ("kept", None, None)
        } else if let Some(t) = mark
            .and_then(|m| live(m, now).filter_map(|k| k.until_ms).max())
            .filter(|_| label == Some(RetainedBecause::Pinned))
        {
            ("until", Some(t), None)
        } else if let Some(t) = mark.and_then(|m| m.keep_until_ms).filter(|_| {
            matches!(
                label,
                Some(RetainedBecause::Manual | RetainedBecause::BeforeRestore)
            )
        }) {
            ("until", Some(t), None)
        } else {
            thinning_stays(
                label,
                o.last_modified.millis(),
                now,
                self.edge.retention_ms(),
                self.forget_at(name),
            )
        };
        let release = if self.can_manage {
            released_with(record, name, self.by)
        } else {
            Vec::new()
        };
        let can_release_keep = !release.is_empty();
        let release_removes = can_release_keep
            && self
                .files
                .iter()
                .position(|f| f.name == o.name)
                .is_some_and(|i| {
                    unheld_after_release(
                        record,
                        self.files,
                        i,
                        &release,
                        self.edge.inner().config.retention_days,
                        now,
                    )
                });
        let created_by = mark.filter(|m| m.kind == MarkKind::Manual).map(|m| {
            let kind = match (m.by_key, self.edge.inner().config.role) {
                (true, _) => "key",
                (false, Role::Local) => "local",
                (false, Role::Server) => "user",
            };
            WhoView { kind, name: None }
        });
        SnapshotView {
            id: o.name.to_string(),
            store_id: record.id,
            name_is_default: own_name.is_none(),
            name: own_name.unwrap_or_else(|| {
                format!(
                    "{kind_name}, {} UTC",
                    named_at.utc_minute().unwrap_or_default()
                )
            }),
            note: text
                .and_then(|t| t.note.as_ref())
                .map(|n| n.expose().clone()),
            kind: kind_word,
            taken_at: o.last_modified,
            marked_at: mark
                .filter(|m| m.kind != MarkKind::Auto)
                .map(|m| Timestamp::from_millis(m.marked_ms)),
            restore_bytes: restore_bytes(self.files, o.name),
            kept: keeper.is_some(),
            can_release_keep,
            released_keep: None,
            kept_by: keeper.map(|k| who_kept(k, &self.sets)),
            kept_at: keeper.map(|k| Timestamp::from_millis(k.at_ms)),
            release_removes,
            created_by,
            set_ids: mark
                .into_iter()
                .flat_map(|m| live(m, now))
                .filter_map(|k| match k.by {
                    KeeperId::Set(id) => Some(id),
                    _ => None,
                })
                .collect(),
            stays,
            stays_until: until.map(Timestamp::from_millis),
            remove_because: because,
            holds_forgotten: record.holds_forgotten(name),
            retained_because: label.map(|l| l.as_str().to_owned()).into_iter().collect(),
            created: None,
            storage: StorageView {
                kind: if o.prev.is_some() { "changes" } else { "full" },
                size_bytes: o.size_bytes,
                based_on: o.prev.map(|p| p.to_string()),
            },
        }
    }

    /// A view of the snapshot named `name`, if it is listed.
    fn view_of(&self, name: SnapshotName) -> Result<SnapshotView, ApiError> {
        self.files
            .iter()
            .find(|o| o.name == name)
            .map(|o| self.view(o))
            .ok_or_else(no_snapshot)
    }

    fn list(&self, hour: Option<i64>, forget_cleanup: ForgetCleanup) -> SnapshotList {
        let mut order: Vec<usize> = (0..self.files.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(self.files[i].name));
        let hour_of = |i: usize| {
            self.files[i]
                .last_modified
                .millis()
                .div_euclid(HOUR_MS)
                .saturating_mul(HOUR_MS)
        };
        let files = restore_files(self.files);
        order.retain(|&i| {
            let name = self.files[i].name;
            // A waiting entry stays visible while its path is incomplete. Restore
            // selection still requires a complete path.
            (self.labels[i] == Some(RetainedBecause::Waiting)
                || complete_restore_point(self.record, &files, name, self.now))
                && !self.record.snapshot_removed(name.into(), self.now)
        });
        let folded = |i: &usize| self.labels[*i] == Some(RetainedBecause::Chain);
        let items = order
            .iter()
            .filter(|i| self.labels[**i].is_some())
            .filter(|i| match hour {
                Some(h) => folded(i) && hour_of(**i) == h,
                None => !folded(i),
            })
            .map(|&i| self.view(&self.files[i]))
            .collect();
        let mut hours: Vec<FoldedHour> = Vec::new();
        for i in order.iter().filter(|i| hour.is_none() && folded(i)) {
            let h = Timestamp::from_millis(hour_of(*i));
            match hours.iter_mut().find(|f| f.hour == h) {
                Some(f) => f.count += 1,
                None => hours.push(FoldedHour { hour: h, count: 1 }),
            }
        }
        let (record, now) = (self.record, self.now);
        let pending_forget = record
            .pending_purges
            .iter()
            .filter(|p| !p.due_by(now))
            .min_by_key(|p| p.first)
            .map(|p| {
                let at = self.taken_at(p.first);
                PendingForget {
                    at,
                    removes_older_at: Timestamp::from_millis(purge_due(p, at, now)),
                    estimated: p.due_ms.is_none(),
                }
            });
        SnapshotList {
            items,
            folded: hours,
            pending_forget,
            forget_cleanup,
            restore: record
                .last_restore
                .as_ref()
                .map(|r| restore_view(record, r, self.files)),
            limits: SnapshotLimits {
                manual: manual_count(record, now) as u64,
                manual_max: MANUAL_PER_STORE as u64,
                kept: kept_count(record, now) as u64,
                kept_max: u64::from(self.edge.inner().config.kept_snapshots_per_store),
            },
            people: None,
        }
    }
}

fn restore_view(record: &StoreRecord, r: &StoreRestore, files: &[SnapshotObject]) -> RestoreView {
    let target = r.target.name().map(|n| n.to_string()).unwrap_or_default();
    let taken_at = r
        .target
        .name()
        .and_then(|n| files.iter().find(|o| o.name == n))
        .map(|o| o.last_modified);
    let one = |s: &[RestoreState]| u64::from(s.contains(&r.state));
    RestoreView {
        id: Some(r.id),
        scope: ScopeView {
            kind: "store",
            id: record.id,
        },
        target: RestoreTarget {
            snapshot: target.clone(),
        },
        dry_run: false,
        state: state_text(r.state),
        reason: r.reason.clone(),
        requested_by: who_asked(record, r.by),
        requested_at: Timestamp::from_millis(r.at_ms),
        finished_at: r.finished_ms.map(Timestamp::from_millis),
        before: r.before.and_then(Newest::name).map(|n| n.to_string()),
        undoes: r.undoes,
        brings_back_forgotten: r.undo_forgets,
        totals: RestoreTotals {
            stores: 1,
            restored: one(&[RestoreState::Done, RestoreState::Undone]),
            waiting: one(&[RestoreState::Waiting, RestoreState::Running]),
            unchanged: 0,
            skipped: one(&[RestoreState::Cancelled]),
            failed: one(&[RestoreState::Failed, RestoreState::Expired]),
        },
        stores: vec![RestoreStore {
            store_id: record.id,
            name: record.name.expose().clone(),
            snapshot: RestorePick {
                id: target,
                taken_at,
            },
            state: state_text(r.state),
            reason: r.reason.clone(),
        }],
    }
}

/// The store's last restore, for the store status: the shell shows it on every screen.
pub(crate) async fn last_restore(
    edge: &EdgeState,
    record: &StoreRecord,
) -> Result<Option<RestoreView>, ApiError> {
    let Some(last) = record.last_restore.as_ref() else {
        return Ok(None);
    };
    // The store status serves without the bucket: a listing that fails leaves out only
    // the times of the restore's snapshots.
    let files = match edge.place() {
        Ok(place) => place.files(record.id).await.unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    Ok(Some(restore_view(record, last, &files)))
}

/// The store's last restore as JSON, for a store status built by hand.
pub async fn last_restore_json(
    edge: &EdgeState,
    record: &StoreRecord,
) -> Result<Option<serde_json::Value>, ApiError> {
    last_restore(edge, record)
        .await?
        .map(|v| serde_json::to_value(v).map_err(|_| ApiError::internal()))
        .transpose()
}

// The routes. Each handler of `/v1/stores/{id}/...` has a twin with no store ID that acts
// on the store the credential selects; both run the same function.

#[utoipa::path(get, path = "/v1/stores/{id}/snapshots", tag = "snapshots",
    params(("hour" = Option<String>, Query, description = "An RFC 3339 hour: list the points folded into it")),
    responses((status = 200, body = SnapshotList), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn list_snapshots(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    list(&edge, &c, store_id(&id)?, q).await
}

#[utoipa::path(get, path = "/v1/snapshots", tag = "snapshots",
    params(("hour" = Option<String>, Query, description = "An RFC 3339 hour: list the points folded into it")),
    responses((status = 200, body = SnapshotList), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn list_selected(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Extension(ctx): Extension<RequestContext>,
    q: QueryMap,
) -> Answer {
    list(&edge, &c, ctx.store_id, q).await
}

async fn list(edge: &EdgeState, c: &Caller, id: StoreId, mut q: QueryMap) -> Answer {
    let a = edge.acting(c, id, Act::Look).await?;
    let hour = q
        .text("hour")?
        .map(|h| {
            Timestamp::parse_rfc3339(&h)
                .map(|t| t.millis().div_euclid(HOUR_MS) * HOUR_MS)
                .map_err(|_| ApiError::invalid_argument("hour", "hour must be an RFC 3339 time"))
        })
        .transpose()?;
    q.finish()?;
    let place = edge.place()?;
    let files = place.files(id).await?;
    let record = &edge.reread(&a.store.value).await?;
    let stores = &edge.inner().stores;
    let mut texts = stores
        .snapshot_texts(record.id)
        .await
        .map_err(state_error)?;
    // Names and notes of snapshots that are gone go too. A name above every listed file
    // may be a snapshot saved since the listing: it stays.
    let highest = files.iter().map(|o| o.name).max();
    let gone: Vec<SnapshotName> = texts
        .iter()
        .map(|(n, _)| *n)
        .filter(|n| highest.is_some_and(|h| *n < h) && !files.iter().any(|o| o.name == *n))
        .collect();
    for name in &gone {
        let empty = SnapshotText {
            name: None,
            note: None,
        };
        stores
            .set_snapshot_text(record.id, *name, &empty)
            .await
            .map_err(state_error)?;
    }
    texts.retain(|(n, _)| !gone.contains(n));
    let now = edge.now();
    let (live, locked) = if record.rebase.is_some_and(|w| w.overdue(now)) {
        place.cleanup_context(record).await
    } else {
        (true, false)
    };
    let mut list = Listing::new(edge, record, &files, &texts, &a)
        .await
        .list(hour, forget_cleanup(edge, record, now, live, locked).await?);
    if record.shared && a.person && hour.is_none() {
        let members = edge
            .inner()
            .members
            .list(record.id)
            .await
            .map_err(state_error)?;
        list.people = Some(members.len() as u64 + 1);
    }
    json(StatusCode::OK, &list)
}

/// Sets the name and the note of a snapshot: `Some(None)` clears one, `None` leaves it.
async fn set_text(
    edge: &EdgeState,
    store: StoreId,
    name: SnapshotName,
    own_name: Option<Option<String>>,
    note: Option<Option<String>>,
) -> Result<(), ApiError> {
    if own_name.is_none() && note.is_none() {
        return Ok(());
    }
    let stores = &edge.inner().stores;
    let mut text = stores
        .snapshot_text(store, name)
        .await
        .map_err(state_error)?
        .map_or(
            SnapshotText {
                name: None,
                note: None,
            },
            |t| t.value,
        );
    if let Some(n) = own_name {
        text.name = n.map(Sensitive::new);
    }
    if let Some(n) = note {
        text.note = n.filter(|n| !n.is_empty()).map(Sensitive::new);
    }
    stores
        .set_snapshot_text(store, name, &text)
        .await
        .map_err(state_error)
}

/// The view of snapshot `name` after a change, from a fresh listing.
async fn view_after(
    edge: &EdgeState,
    a: &Acting,
    place: &dyn SnapshotPlace,
    record: &StoreRecord,
    name: SnapshotName,
) -> Result<SnapshotView, ApiError> {
    let files = place.files(record.id).await?;
    let texts = edge
        .inner()
        .stores
        .snapshot_texts(record.id)
        .await
        .map_err(state_error)?;
    Listing::new(edge, record, &files, &texts, a)
        .await
        .view_of(name)
}

#[utoipa::path(post, path = "/v1/stores/{id}/snapshots", tag = "snapshots", request_body = SnapshotNow,
    responses((status = 201, body = SnapshotView), (status = 200, description = "Nothing changed since the newest snapshot", body = SnapshotView),
        (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn snapshot_now(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
    JsonBody(body): JsonBody<SnapshotNow>,
) -> Answer {
    take(&edge, &c, store_id(&id)?, q, body).await
}

#[utoipa::path(post, path = "/v1/snapshots", tag = "snapshots", request_body = SnapshotNow,
    responses((status = 201, body = SnapshotView), (status = 200, description = "Nothing changed since the newest snapshot", body = SnapshotView),
        (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn snapshot_now_selected(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Extension(ctx): Extension<RequestContext>,
    q: QueryMap,
    JsonBody(body): JsonBody<SnapshotNow>,
) -> Answer {
    take(&edge, &c, ctx.store_id, q, body).await
}

async fn force_save(
    edge: &EdgeState,
    place: &dyn SnapshotPlace,
    id: StoreId,
    verb: StoreVerb,
) -> Result<Option<SnapshotName>, ApiError> {
    // A save is forced at most once a minute per store; with nothing unsaved the newest
    // snapshot already is the store.
    let forced = verb == StoreVerb::Compact || place.unsaved(id).await?;
    if forced {
        let now = edge.now();
        let last = edge
            .inner()
            .forced
            .lock()
            .ok()
            .and_then(|m| m.get(&id).copied());
        if let Some(wait) = last
            .map(|t| t + FORCED_SAVE_GAP_MS - now)
            .filter(|w| *w > 0)
        {
            return Err(ApiError::new(
                Code::RateLimited,
                "Snapshot now saves a store at most once a minute.",
            )
            .with_retry_after(seconds(wait)));
        }
    }
    let captured = if verb == StoreVerb::Compact {
        Some(place.compact(id).await?)
    } else {
        place.call(id, verb).await?;
        None
    };
    if forced && let Ok(mut m) = edge.inner().forced.lock() {
        let now = edge.now();
        m.retain(|_, t| now - *t < FORCED_SAVE_GAP_MS);
        m.insert(id, now);
    }
    Ok(captured)
}

/// Snapshot now.
async fn take(edge: &EdgeState, c: &Caller, id: StoreId, q: QueryMap, body: SnapshotNow) -> Answer {
    q.finish()?;
    let a = edge.acting(c, id, Act::Take).await?;
    let keep = body.keep == Some(true);
    if keep {
        // Keeping is managing.
        edge.acting(c, id, Act::Manage).await?;
    }
    a.may_name(body.name.is_some() || body.note.is_some())?;
    if a.store.value.deleted_at_ms.is_some() {
        return Err(conflict("Undo the deletion first."));
    }
    let own_name = body
        .name
        .as_deref()
        .map(|n| checked_text("name", n))
        .transpose()?;
    let note = body
        .note
        .as_deref()
        .map(|n| checked_text("note", n))
        .transpose()?;
    let place = edge.place()?;
    let verb = snapshot_verb(edge, body.full)?;
    let captured = force_save(edge, &*place, id, verb).await?.map(Newest::from);
    let now = edge.now();
    let until = now.saturating_add(edge.retention_ms());
    let keeper = a.keeper(now);
    // Keys and access tokens hold a few of the manual snapshots, and replace their own.
    let by_key = !a.person;
    let kept_max = edge.inner().config.kept_snapshots_per_store;
    // A keep made with the snapshot is in the app's changes; making one is not.
    let kept = |old: &StoreRecord, new: &StoreRecord| {
        captured
            .or(new.newest)
            .and_then(Newest::name)
            .map(|n| mark_events(edge, Some(&a), n, old, new))
            .unwrap_or_default()
    };
    let ((created, newest, kept), after, files) = change_with_listing(
        edge,
        &a.store.value,
        &*place,
        keep,
        kept,
        &[],
        |r, files| {
            let newest = captured
                .or(r.newest)
                .ok_or_else(|| conflict("This store has no snapshot yet."))?;
            if let Some(captured) = captured
                && !files
                    .iter()
                    .any(|f| Some(f.name) == captured.name() && f.prev.is_none())
            {
                return Err(MarkRefused::StaleListing);
            }
            let created = r.mark_of(newest, now).map_err(marks_full)?.kind != MarkKind::Manual;
            if created {
                if by_key {
                    replace_key_made(r, now);
                }
                if manual_count(r, now) >= MANUAL_PER_STORE {
                    return Err(snapshot_limit(format!(
                        "This store already has {MANUAL_PER_STORE} manual snapshots. Delete one, \
                         or wait until the oldest expires."
                    ))
                    .into());
                }
                let mark = r.mark_of(newest, now).map_err(marks_full)?;
                mark.kind = MarkKind::Manual;
                mark.marked_ms = now;
                mark.keep_until_ms = Some(mark.keep_until_ms.unwrap_or(until).max(until));
                mark.by_key = by_key;
            }
            let kept = keep
                .then(|| keep_in(r, newest, keeper, files, kept_max, now))
                .transpose()?;
            Ok((created, newest, kept))
        },
    )
    .await?;
    let name = newest.name().ok_or_else(ApiError::internal)?;
    if let Some(change) = kept {
        check_kept_path(edge, &*place, &after.value, name, keeper, change, &files).await?;
    }
    if created {
        set_text(edge, id, name, own_name.map(Some), note.map(Some)).await?;
    }
    let mut view = view_after(edge, &a, &*place, &after.value, name).await?;
    view.created = Some(created);
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    json(status, &view)
}

#[utoipa::path(patch, path = "/v1/stores/{id}/snapshots/{snapshotId}", tag = "snapshots",
    request_body = UpdateSnapshot,
    responses((status = 200, body = SnapshotView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn update_snapshot(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path((id, snapshot)): Path<(String, String)>,
    q: QueryMap,
    JsonBody(body): JsonBody<UpdateSnapshot>,
) -> Answer {
    update(&edge, &c, store_id(&id)?, &snapshot, q, body).await
}

#[utoipa::path(patch, path = "/v1/snapshots/{snapshotId}", tag = "snapshots",
    request_body = UpdateSnapshot,
    responses((status = 200, body = SnapshotView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn update_selected(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Extension(ctx): Extension<RequestContext>,
    Path(snapshot): Path<String>,
    q: QueryMap,
    JsonBody(body): JsonBody<UpdateSnapshot>,
) -> Answer {
    update(&edge, &c, ctx.store_id, &snapshot, q, body).await
}

async fn update(
    edge: &EdgeState,
    c: &Caller,
    id: StoreId,
    snapshot: &str,
    q: QueryMap,
    body: UpdateSnapshot,
) -> Answer {
    q.finish()?;
    let a = edge.acting(c, id, Act::Manage).await?;
    a.may_name(body.name.is_some() || body.note.is_some())?;
    let name = snapshot_name(snapshot)?;
    let own_name = body
        .name
        .map(|n| n.as_deref().map(|n| checked_text("name", n)).transpose())
        .transpose()?;
    let note = body
        .note
        .map(|n| n.as_deref().map(|n| checked_text("note", n)).transpose())
        .transpose()?;
    let place = edge.place()?;
    let (after, released) = change_marks(edge, &a, &*place, name, body.kept, body.deleted).await?;
    set_text(edge, id, name, own_name, note).await?;
    let mut view = view_after(edge, &a, &*place, &after, name).await?;
    view.released_keep = (body.kept == Some(false)).then_some(released);
    json(StatusCode::OK, &view)
}

#[utoipa::path(delete, path = "/v1/stores/{id}/snapshots/{snapshotId}", tag = "snapshots",
    responses((status = 204, description = "Removed in 24 hours unless undone"), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn delete_snapshot(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path((id, snapshot)): Path<(String, String)>,
    q: QueryMap,
) -> Answer {
    delete(&edge, &c, store_id(&id)?, &snapshot, q).await
}

#[utoipa::path(delete, path = "/v1/snapshots/{snapshotId}", tag = "snapshots",
    responses((status = 204, description = "Removed in 24 hours unless undone"), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn delete_selected(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Extension(ctx): Extension<RequestContext>,
    Path(snapshot): Path<String>,
    q: QueryMap,
) -> Answer {
    delete(&edge, &c, ctx.store_id, &snapshot, q).await
}

async fn delete(edge: &EdgeState, c: &Caller, id: StoreId, snapshot: &str, q: QueryMap) -> Answer {
    q.finish()?;
    let a = edge.acting(c, id, Act::Manage).await?;
    let name = snapshot_name(snapshot)?;
    let place = edge.place()?;
    change_marks(edge, &a, &*place, name, None, Some(true)).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Keep, stop keeping, delete and undo delete of a listed snapshot, in one record update.
async fn change_marks(
    edge: &EdgeState,
    a: &Acting,
    place: &dyn SnapshotPlace,
    name: SnapshotName,
    kept: Option<bool>,
    deleted: Option<bool>,
) -> Result<(StoreRecord, bool), ApiError> {
    let record = &a.store.value;
    if kept.is_none() && deleted.is_none() {
        let files = place.files(record.id).await?;
        if record.snapshot_removed(name.into(), edge.now())
            || !complete_restore_point(record, &restore_files(&files), name, edge.now())
        {
            return Err(no_snapshot());
        }
        return Ok((record.clone(), false));
    }
    let now = edge.now();
    let keeper = a.keeper(now);
    let kept_max = edge.inner().config.kept_snapshots_per_store;
    let days = edge.inner().config.retention_days;
    let at = Newest::from(name);
    let ((keep, released), after, files) = change_with_listing(
        edge,
        record,
        place,
        kept == Some(true),
        |old, new| mark_events(edge, Some(a), name, old, new),
        &[],
        |r, files| {
            if !complete_restore_point(r, &restore_files(files), name, now) {
                return Err(no_snapshot().into());
            }
            if r.snapshot_removed(at, now) && (kept == Some(true) || deleted == Some(false)) {
                return Err(snapshot_gone().into());
            }
            let mut keep = None;
            let mut released = false;
            match kept {
                Some(true) => {
                    keep = Some(keep_in(r, at, keeper, files, kept_max, now)?);
                }
                Some(false) => {
                    // Nothing else retains it: it goes 24 hours from now, and can be kept
                    // again until then.
                    let release = released_with(r, at, keeper.by);
                    released = !release.is_empty();
                    let unheld = released
                        && files.iter().position(|o| o.name == name).is_some_and(|i| {
                            unheld_after_release(r, files, i, &release, days, now)
                        });
                    for by in release {
                        r.release(at, by, now);
                    }
                    if released {
                        r.recount_kept(files, now)
                            .ok_or(MarkRefused::StaleListing)?;
                    }
                    if unheld {
                        let mark = r.mark_of(at, now).map_err(marks_full)?;
                        if mark.delete_due_ms.is_none() {
                            mark.delete_due_ms = Some(now.saturating_add(UNDO_WINDOW_MS));
                            mark.released = true;
                        }
                    }
                }
                None => {}
            }
            match deleted {
                Some(true) => {
                    if r.newest == Some(at) || files.iter().map(|o| o.name).max() == Some(name) {
                        return Err(conflict("The newest snapshot cannot be deleted.").into());
                    }
                    if r.restore.is_some_and(|x| x.target == at) {
                        return Err(conflict("A restore is loading this snapshot.").into());
                    }
                    if r.marks.iter().any(|m| m.name == at && m.kept_at(now)) {
                        return Err(conflict("Stop keeping it first.").into());
                    }
                    let mark = r.mark_of(at, now).map_err(marks_full)?;
                    if mark.delete_due_ms.is_none() {
                        mark.delete_due_ms = Some(now.saturating_add(UNDO_WINDOW_MS));
                    }
                    mark.released = false;
                }
                Some(false) => {
                    if r.marks.iter().any(|m| m.name == at) {
                        let mark = r.mark_of(at, now).map_err(marks_full)?;
                        mark.delete_due_ms = None;
                        mark.released = false;
                    }
                    r.drop_spent_marks(now);
                }
                None => {}
            }
            Ok((keep, released))
        },
    )
    .await?;
    if let Some(change) = keep {
        check_kept_path(edge, place, &after.value, name, keeper, change, &files).await?;
    }
    Ok((after.value, released))
}

#[utoipa::path(get, path = "/v1/stores/{id}/restore", tag = "snapshots",
    responses((status = 200, body = RestoreView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn get_restore(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    last(&edge, &c, store_id(&id)?, q).await
}

#[utoipa::path(get, path = "/v1/restore", tag = "snapshots",
    responses((status = 200, body = RestoreView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn get_restore_selected(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Extension(ctx): Extension<RequestContext>,
    q: QueryMap,
) -> Answer {
    last(&edge, &c, ctx.store_id, q).await
}

async fn last(edge: &EdgeState, c: &Caller, id: StoreId, q: QueryMap) -> Answer {
    q.finish()?;
    let a = edge.acting(c, id, Act::Look).await?;
    let place = edge.place()?;
    let record = &a.store.value;
    let last = record
        .last_restore
        .as_ref()
        .ok_or_else(|| ApiError::not_found("This store has not been restored"))?;
    let files = place.files(record.id).await?;
    json(StatusCode::OK, &restore_view(record, last, &files))
}

#[utoipa::path(post, path = "/v1/stores/{id}/restore", tag = "snapshots", request_body = RestoreRequest,
    responses((status = 202, body = RestoreView), (status = 200, description = "A dry run: the pick", body = RestoreView),
        (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn restore(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
    JsonBody(body): JsonBody<RestoreRequest>,
) -> Answer {
    restore_to(&edge, &c, store_id(&id)?, q, body).await
}

#[utoipa::path(post, path = "/v1/restore", tag = "snapshots", request_body = RestoreRequest,
    responses((status = 202, body = RestoreView), (status = 200, description = "A dry run: the pick", body = RestoreView),
        (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn restore_selected(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Extension(ctx): Extension<RequestContext>,
    q: QueryMap,
    JsonBody(body): JsonBody<RestoreRequest>,
) -> Answer {
    restore_to(&edge, &c, ctx.store_id, q, body).await
}

async fn restore_to(
    edge: &EdgeState,
    c: &Caller,
    id: StoreId,
    q: QueryMap,
    body: RestoreRequest,
) -> Answer {
    q.finish()?;
    may_undo_forgets(c, body.undo_forgets)?;
    let a = edge.acting(c, id, Act::Manage).await?;
    let place = edge.place()?;
    let files = place.files(id).await?;
    let record = &edge.reread(&a.store.value).await?;
    let target = match (&body.snapshot, body.at) {
        (Some(s), None) => {
            let name: SnapshotName = s
                .parse()
                .map_err(|_| ApiError::invalid_argument("snapshot", "not a snapshot ID"))?;
            (complete_restore_point(record, &restore_files(&files), name, edge.now())
                && !record.snapshot_removed(name.into(), edge.now()))
            .then_some(name)
            .ok_or_else(no_snapshot)?
        }
        (None, Some(at)) => pick_at(
            record,
            &files,
            at,
            edge.inner().config.retention_days,
            edge.now(),
        )?,
        _ => {
            return Err(ApiError::invalid_argument(
                "snapshot",
                "send either snapshot or at",
            ));
        }
    };
    if body.dry_run == Some(true) {
        let mut view = dry_run(edge, &a, record, target, &files);
        view.brings_back_forgotten = record.holds_forgotten(target.into());
        return json(StatusCode::OK, &view);
    }
    let undo_forgets = body.undo_forgets == Some(true);
    begin(edge, &a, &*place, record, target, undo_forgets, None).await
}

fn restore_files(files: &[SnapshotObject]) -> Vec<SnapshotFile> {
    files
        .iter()
        .map(|file| SnapshotFile {
            name: file.name,
            prev: file.prev,
        })
        .collect()
}

/// A retained file may still be waiting for part of its path. Leave the checks on
/// targets below the forget floor to the restore record.
fn complete_restore_point(
    record: &StoreRecord,
    files: &[SnapshotFile],
    target: SnapshotName,
    now: i64,
) -> bool {
    let floor = record.floor_at(now).and_then(Newest::name);
    path(files, target).is_some_and(|path| {
        floor.is_none_or(|floor| target < floor || path[0].name >= floor)
            && !record.snapshot_path_rejected(path.iter().map(|file| file.name))
    })
}

/// The newest point at or before `at`.
fn pick_at(
    record: &StoreRecord,
    files: &[SnapshotObject],
    at: Timestamp,
    retention_days: u32,
    now: i64,
) -> Result<SnapshotName, ApiError> {
    let labels = labels(record, files, retention_days, now);
    let paths = restore_files(files);
    let mut retained: Vec<&SnapshotObject> = files
        .iter()
        .zip(&labels)
        .filter(|(o, l)| l.is_some() && !record.snapshot_removed(o.name.into(), now))
        .map(|(o, _)| o)
        .collect();
    retained.sort_unstable_by_key(|o| (o.last_modified, o.name));
    let (before, after) = retained.split_at(retained.partition_point(|o| o.last_modified <= at));
    let complete = |o: &&SnapshotObject| complete_restore_point(record, &paths, o.name, now);
    if let Some(o) = before.iter().copied().rev().find(complete) {
        return Ok(o.name);
    }
    let oldest = after
        .iter()
        .copied()
        .find(complete)
        .map(|o| o.last_modified);
    Err(ApiError::not_found(
        match oldest.and_then(Timestamp::utc_day_minute) {
            Some(t) => format!("The oldest snapshot is from {t} UTC."),
            None => "This store has no snapshot yet.".to_owned(),
        },
    ))
}

fn dry_run(
    edge: &EdgeState,
    a: &Acting,
    record: &StoreRecord,
    target: SnapshotName,
    files: &[SnapshotObject],
) -> RestoreView {
    let r = StoreRestore {
        id: Uuid::nil(),
        target: target.into(),
        before: None,
        by: a.actor,
        at_ms: edge.now(),
        state: RestoreState::Waiting,
        reason: None,
        forget_epoch_at_request: record.forget_epoch,
        undo_forgets: false,
        undoes: None,
        scope_restore: None,
        recent_ms: Vec::new(),
        finished_ms: None,
    };
    let mut view = restore_view(record, &r, files);
    view.id = None;
    view.dry_run = true;
    view
}

/// Writes the restore of `target` with the request checks, makes sure the target is still
/// listed, closes the store and opens it again in the background: the open loads the
/// target.
async fn begin(
    edge: &EdgeState,
    a: &Acting,
    place: &dyn SnapshotPlace,
    record: &StoreRecord,
    target: SnapshotName,
    undo_forgets: bool,
    undoes: Option<Uuid>,
) -> Answer {
    let now = edge.now();
    let ask = RestoreAsk {
        id: Uuid::now_v7(),
        target: target.into(),
        by: a.actor,
        person: a.person,
        undo_forgets,
        below_floor: false,
        undoes,
        scope_restore: None,
    };
    let detail = json!({ "restore": ask.id, "snapshot": target.to_string() });
    let started = |_: &StoreRecord, new: &StoreRecord| {
        let action = if undoes.is_some() {
            AppAction::RestoreUndone
        } else {
            AppAction::RestoreStarted
        };
        let mut events = vec![a.event(edge, action, Some(detail.clone()))];
        if undo_forgets && new.holds_forgotten(target.into()) {
            events.push(a.event(edge, AppAction::ForgetUndone, Some(detail.clone())));
        }
        events
    };
    let (earlier, after) = edge
        .change_noted(record, started, |r| {
            if r.snapshot_removed(ask.target, now) {
                return Err(snapshot_gone().into());
            }
            let earlier = r.last_restore.clone();
            r.drop_expired_set_keepers(now);
            r.begin_restore(&ask, now)
                .map_err(|why| Refused(begin_refused(why)))?;
            Ok(earlier)
        })
        .await?;
    // Ended before the store was closed for it. One that still waits never started, and
    // leaves the store's last restore and the restore rate as they were; one an open began
    // loading meanwhile is cancelled, so its commit is refused. The system ends it.
    let detail = &detail;
    let before = earlier.clone();
    let end = |reason: ApiError| async move {
        let now = edge.now();
        let ended = |old: &StoreRecord, new: &StoreRecord| {
            if old.last_restore == new.last_restore {
                return Vec::new();
            }
            vec![edge.event_by(
                None,
                AppAction::RestoreCancelled,
                None,
                Some(detail.clone()),
            )]
        };
        let cancelled = edge
            .finish_change(record.id, ended, |r| {
                let ours = !r.withdraw_restore(ask.id, before.clone(), now)
                    && r.waiting_restore().is_some_and(|(id, _)| id == ask.id);
                if ours {
                    r.drop_expired_set_keepers(now);
                    r.cancel_restore(Some(now));
                }
                Ok(ours)
            })
            .await?;
        if cancelled == Some(true) {
            counted_restore("cancelled");
        }
        Err::<Response, _>(reason)
    };
    // Written first, then the listing: a removal that raced the request is seen here.
    let files = place.files(record.id).await?;
    if !complete_restore_point(&after.value, &restore_files(&files), target, now) {
        return end(snapshot_gone()).await;
    }
    if undo_forgets && after.value.holds_forgotten(target.into()) {
        tracing::warn!(
            store_id = %record.id,
            snapshot = %target,
            kind = "forget_undone",
            by = ?ask.by,
            "a restore brings forgotten memories back"
        );
    }
    if let Err(e) = place.call(record.id, StoreVerb::Close).await {
        // The storage allowance and the upload budget say why the save failed.
        let why = if save_refused(&e) {
            e
        } else {
            ApiError::unavailable(5)
        };
        return end(why).await;
    }
    tokio::spawn(open_for_restore(
        edge.clone(),
        record.id,
        ask.id,
        earlier,
        now + RESTORE_OPEN_MS,
        0,
    ));
    let files = place.files(record.id).await?;
    let last = after
        .value
        .last_restore
        .as_ref()
        .ok_or_else(ApiError::internal)?;
    json(
        StatusCode::ACCEPTED,
        &restore_view(&after.value, last, &files),
    )
}

/// How long after it was asked for a restore's open is tried: past the 2 hours a server
/// gives a container to park before it stops it.
const RESTORE_OPEN_MS: i64 = 3 * 60 * 60 * 1000;
/// The pause between two tries of a restore's open.
const RESTORE_OPEN_RETRY: std::time::Duration = std::time::Duration::from_secs(2);

/// A save refused for the storage allowance or the upload budget: a store call says why it
/// failed with these.
pub fn save_refused(e: &ApiError) -> bool {
    e.reason == Some(crate::error::QUOTA) || e.code == Code::RateLimited
}

/// How long after it was asked for a restore that still waits is opened by the reconcile
/// leader too: the router that took it may have stopped.
pub const RESTORE_REDRIVE_MS: i64 = 5 * 60 * 1000;

/// Opens the store so that its open loads the restore `id`. While that restore still
/// waits after a failed open (the container that held the store is still parking, say),
/// the open is tried again. One still waiting at `ends_at_ms`, and one whose open is
/// refused because the save before it was (a park that failed, and the store closed where
/// its container serves again) `refused_wait_ms` after that refusal, end as a restore whose
/// close failed does: it never started, and `earlier`, the last restore before it, is the
/// store's last restore again, so that one can still be undone. Such an end is counted as
/// `failed`. A failed read or write of the record is tried again; the loop ends only with
/// the restore's wait, or with the store, and then takes back a park its closes asked for
/// (`SnapshotPlace::restore_ended`). One task of a process drives a restore.
async fn open_for_restore(
    edge: EdgeState,
    store: StoreId,
    id: Uuid,
    earlier: Option<StoreRestore>,
    ends_at_ms: i64,
    refused_wait_ms: i64,
) {
    let Ok(place) = edge.place() else {
        return;
    };
    let Some(_driving) = Driving::start(&edge, id) else {
        return;
    };
    let waits = |r: &StoreRecord| {
        r.last_restore
            .as_ref()
            .is_some_and(|l| l.id == id && l.state == RestoreState::Waiting)
    };
    // The refusal of the save before the open, and when it came.
    let mut refused: Option<(i64, ApiError)> = None;
    loop {
        match edge.inner().stores.get(store).await {
            Ok(Some(r)) if waits(&r.value) => {}
            Ok(_) => break,
            Err(e) => {
                let e = state_error(e);
                tracing::debug!(store_id = %store, kind = ?e.code, "a waiting restore's record could not be read; it is read again");
                tokio::time::sleep(RESTORE_OPEN_RETRY).await;
                continue;
            }
        }
        let now = edge.now();
        let end = match &refused {
            Some((at, e)) => (now - at >= refused_wait_ms).then_some((e.code, e.reason)),
            None => (now >= ends_at_ms).then_some((Code::Unavailable, Some("not_opened"))),
        };
        if let Some((kind, reason)) = end {
            if settle(&edge, store, |r| {
                r.withdraw_restore(id, earlier.clone(), now)
            })
            .await
            {
                counted_restore("failed");
                tracing::warn!(store_id = %store, kind = ?kind, reason, "a restore was dropped: its store could not be saved or opened for it");
            }
            break;
        }
        if refused.is_none() {
            match place.call(store, StoreVerb::Open).await {
                Ok(()) => break,
                Err(e) if save_refused(&e) => {
                    refused = Some((now, e));
                    continue;
                }
                Err(e) => {
                    tracing::debug!(store_id = %store, kind = ?e.code, "a restore's open failed; it is tried again");
                }
            }
        }
        tokio::time::sleep(RESTORE_OPEN_RETRY).await;
    }
    place.restore_ended(store).await;
}

/// Writes `decide` into the store's record, again after a failed write, until it is
/// written or the store is gone; whether `decide` said it changed the record.
async fn settle(
    edge: &EdgeState,
    store: StoreId,
    mut decide: impl FnMut(&mut StoreRecord) -> bool,
) -> bool {
    loop {
        match edge
            .finish_change(store, |_, _| Vec::new(), |r| Ok(decide(r)))
            .await
        {
            Ok(changed) => return changed.unwrap_or(false),
            Err(e) => {
                tracing::debug!(store_id = %store, kind = ?e.code, "a restore's end could not be written; it is written again");
                tokio::time::sleep(RESTORE_OPEN_RETRY).await;
            }
        }
    }
}

/// A restore whose open a task of this process drives, until the task ends.
struct Driving(EdgeState, Uuid);

impl Driving {
    fn start(edge: &EdgeState, id: Uuid) -> Option<Self> {
        let mut driving = edge
            .inner()
            .driving
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        driving.insert(id).then(|| Self(edge.clone(), id))
    }
}

impl Drop for Driving {
    fn drop(&mut self) {
        let mut driving = self
            .0
            .inner()
            .driving
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        driving.remove(&self.1);
    }
}

/// Drives the open of every restore still waiting `RESTORE_REDRIVE_MS` after it was asked
/// for that no task of this process drives yet, as the route that took it does: that
/// router may have stopped. The reconcile leader runs it, one router at a time. It gives
/// each such restore `RESTORE_OPEN_MS` plus `RESTORE_REDRIVE_MS` from when it starts
/// driving it, so a restore left waiting through a long outage is still opened, and one
/// whose route's loop runs is ended by that loop first. The record carries the earlier
/// restore if this request is withdrawn. The driver ends one whose save is refused only `RESTORE_REDRIVE_MS` after the refusal, by when the route's own
/// loop, which knows the restore before, has ended it if it runs. A restore an operator
/// asked for (`knoggin admin restore`) is left to the store's next open, as that command
/// says.
// ponytail: reads every store's record; an index of waiting restores if that gets slow
pub async fn drive_waiting_restores(edge: &EdgeState) {
    let targets = match knoggin_state::thin_targets(&*edge.inner().db).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(kind = "restore", error = %e, "the stores were not read for restores that still wait");
            return;
        }
    };
    let now = edge.now();
    for t in targets.into_iter().filter(|t| t.restore.is_some()) {
        let Ok(Some(read)) = edge.inner().stores.get(t.store).await else {
            continue;
        };
        let record = read.value;
        let Some(id) = record
            .last_restore
            .as_ref()
            .filter(|l| {
                l.state == RestoreState::Waiting
                    && l.by != Actor::Operator
                    && l.scope_restore.is_none()
                    && now - l.at_ms >= RESTORE_REDRIVE_MS
            })
            .map(|l| l.id)
        else {
            continue;
        };
        let driven = edge
            .inner()
            .driving
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id);
        if !driven {
            tokio::spawn(open_for_restore(
                edge.clone(),
                t.store,
                id,
                None,
                now + RESTORE_OPEN_MS + RESTORE_REDRIVE_MS,
                RESTORE_REDRIVE_MS,
            ));
        }
    }
}

#[utoipa::path(delete, path = "/v1/stores/{id}/restore", tag = "snapshots",
    responses((status = 204, description = "Cancelled"), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn cancel_restore(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
) -> Answer {
    cancel(&edge, &c, store_id(&id)?, q).await
}

#[utoipa::path(delete, path = "/v1/restore", tag = "snapshots",
    responses((status = 204, description = "Cancelled"), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn cancel_selected(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Extension(ctx): Extension<RequestContext>,
    q: QueryMap,
) -> Answer {
    cancel(&edge, &c, ctx.store_id, q).await
}

async fn cancel(edge: &EdgeState, c: &Caller, id: StoreId, q: QueryMap) -> Answer {
    q.finish()?;
    let a = edge.acting(c, id, Act::Manage).await?;
    let place = edge.place()?;
    let now = edge.now();
    let cancelled = |old: &StoreRecord, _: &StoreRecord| {
        let restore = old.last_restore.as_ref().map(|l| l.id);
        vec![a.event(
            edge,
            AppAction::RestoreCancelled,
            Some(json!({ "restore": restore })),
        )]
    };
    edge.change_noted(&a.store.value, cancelled, |r| {
        if r.restore.is_none() {
            return Err(conflict("No restore of this store is waiting or running.").into());
        }
        r.drop_expired_set_keepers(now);
        r.cancel_restore(Some(now));
        Ok(())
    })
    .await?;
    counted_restore("cancelled");
    // A load that already began has its save refused, and the store opens from its newest.
    if let Err(e) = place.call(id, StoreVerb::Close).await {
        tracing::warn!(store_id = %id, kind = ?e.code, "closing a store after a cancelled restore failed");
    }
    place.restore_ended(id).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Counts a restore that ended, by how: `done`, `failed`, `expired` or `cancelled`
/// (`knoggin_restores_total`).
pub fn counted_restore(result: &'static str) {
    metrics::counter!("knoggin_restores_total", "result" => result).increment(1);
}

/// Counts a restore an open or a commit ended without loading or committing it.
pub fn counted_drop(why: knoggin_state::record::RestoreDrop) {
    counted_restore(match why {
        knoggin_state::record::RestoreDrop::Expired => "expired",
        _ => "failed",
    });
}

#[utoipa::path(post, path = "/v1/stores/{id}/restore/undo", tag = "snapshots", request_body = UndoRestore,
    responses((status = 202, body = RestoreView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn undo_restore(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    q: QueryMap,
    JsonBody(body): JsonBody<UndoRestore>,
) -> Answer {
    undo(&edge, &c, store_id(&id)?, q, body).await
}

#[utoipa::path(post, path = "/v1/restore/undo", tag = "snapshots", request_body = UndoRestore,
    responses((status = 202, body = RestoreView), (status = "default", body = crate::edge::openapi::ErrorEnvelope)))]
pub(crate) async fn undo_selected(
    State(edge): Edge,
    Extension(c): Extension<Caller>,
    Extension(ctx): Extension<RequestContext>,
    q: QueryMap,
    JsonBody(body): JsonBody<UndoRestore>,
) -> Answer {
    undo(&edge, &c, ctx.store_id, q, body).await
}

async fn undo(edge: &EdgeState, c: &Caller, id: StoreId, q: QueryMap, body: UndoRestore) -> Answer {
    q.finish()?;
    may_undo_forgets(c, body.undo_forgets)?;
    let a = edge.acting(c, id, Act::Manage).await?;
    let place = edge.place()?;
    let record = &a.store.value;
    let before = record
        .last_restore
        .as_ref()
        .filter(|l| l.id == body.restore && l.state == RestoreState::Done)
        .and_then(|l| l.before)
        .and_then(Newest::name)
        .ok_or_else(|| conflict("Only the store's last finished restore can be undone."))?;
    let files = place.files(record.id).await?;
    if !complete_restore_point(record, &restore_files(&files), before, edge.now()) {
        return Err(snapshot_gone());
    }
    begin(
        edge,
        &a,
        &*place,
        record,
        before,
        body.undo_forgets == Some(true),
        Some(body.restore),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = MILLIS_PER_DAY;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn an_operator_replacing_a_set_keeper_leaves_the_descendants_charge() {
        let now = 20_000 * DAY;
        let at = Timestamp::from_millis(now);
        let base = SnapshotName::new(1, 1).unwrap();
        let child = SnapshotName::new(1, 2).unwrap();
        let files = [
            SnapshotObject {
                name: base,
                prev: None,
                last_modified: at,
                size_bytes: 11,
            },
            SnapshotObject {
                name: child,
                prev: Some(base),
                last_modified: at,
                size_bytes: 5,
            },
        ];
        let set = Keeper {
            by: KeeperId::Set(Uuid::now_v7()),
            operator: false,
            at_ms: now,
            until_ms: None,
            request_id: Some(Uuid::now_v7()),
        };
        let owner = UserId::from_uuid(Uuid::now_v7());
        let mut r = StoreRecord::new(
            StoreId::from_uuid(Uuid::now_v7()),
            owner,
            knoggin_state::record::StoreKind::Personal,
            "Personal store".into(),
            now,
        );
        assert!(keep_in(&mut r, base.into(), set, &files, 10, now).is_ok());
        let independent = Keeper {
            by: KeeperId::User(owner),
            request_id: Some(Uuid::now_v7()),
            ..set
        };
        assert!(keep_in(&mut r, child.into(), independent, &files, 10, now).is_ok());
        assert_eq!(r.marks[0].counted_bytes, 11);
        assert_eq!(r.marks[1].counted_bytes, 5);

        let operator = Keeper {
            operator: true,
            request_id: Some(Uuid::now_v7()),
            ..set
        };
        assert!(keep_in(&mut r, base.into(), operator, &files, 10, now).is_ok());
        assert_eq!(r.marks[0].counted_bytes, 0);
        assert_eq!(r.marks[1].counted_bytes, 16);
        assert_eq!(r.marks[1].owner_charge_id, independent.request_id);
        assert_eq!(r.kept_bytes, 16);
    }

    #[test]
    fn a_window_point_stays_at_most_until_its_last_window_ends() {
        let (week, one_day) = (7 * DAY, DAY);
        let day = 20_000 * DAY;
        // A daily point stays until its day's window ends.
        assert_eq!(
            thinning_stays(
                Some(RetainedBecause::Daily),
                day + 10 * HOUR_MS,
                day + 11 * HOUR_MS,
                week,
                None
            ),
            ("thinning", Some(day + week), None)
        );
        // With one day of retention, yesterday's last hour is still held by the hourly
        // window after its daily window ended.
        let late = day + 23 * HOUR_MS + 30 * 60_000;
        for label in [RetainedBecause::Hourly, RetainedBecause::LastHour] {
            assert_eq!(
                thinning_stays(Some(label), late, day + DAY + 8 * HOUR_MS, one_day, None),
                ("thinning", Some(late + 24 * HOUR_MS), None)
            );
        }
        // A clock ahead counts the point at now.
        let now = day + HOUR_MS;
        assert_eq!(
            thinning_stays(
                Some(RetainedBecause::Hourly),
                now + 5 * HOUR_MS,
                now,
                one_day,
                None
            ),
            ("thinning", Some(now + 24 * HOUR_MS), None)
        );
    }

    #[test]
    fn a_point_held_by_no_window_promises_no_time() {
        let (now, week) = (20_000 * DAY, 7 * DAY);
        for label in [
            RetainedBecause::Chain,
            RetainedBecause::Waiting,
            RetainedBecause::Restore,
        ] {
            assert_eq!(
                thinning_stays(Some(label), now - DAY, now, week, None),
                ("thinning", None, None),
                "{label:?}"
            );
        }
        assert_eq!(
            thinning_stays(None, now - 9 * DAY, now, week, None),
            ("removing", None, Some("expired"))
        );
    }

    #[test]
    fn an_undo_point_goes_with_its_forgets_clean_up_armed_or_not() {
        let (now, week) = (20_000 * DAY, 7 * DAY);
        let due = now + 25 * HOUR_MS;
        assert_eq!(
            thinning_stays(Some(RetainedBecause::Undo), now - DAY, now, week, Some(due)),
            ("removing", Some(due), Some("forget"))
        );
        // Before its full copy: the forget's snapshot, 10 minutes, 24 hours, up to the hour.
        let one = Newest {
            generation: 1,
            sequence: 1,
        };
        let waiting = PendingPurge {
            first: one,
            below: one,
            due_ms: None,
            last_epoch: 0,
        };
        let at = now + 5 * 60_000;
        assert_eq!(
            purge_due(&waiting, Some(Timestamp::from_millis(at)), now),
            now + 25 * HOUR_MS
        );
        let armed = PendingPurge {
            due_ms: Some(due),
            ..waiting
        };
        assert_eq!(purge_due(&armed, None, now), due);
    }
}
