// SPDX-License-Identifier: AGPL-3.0-only
//! The JSON shapes of the control routes, with their OpenAPI schemas under the public
//! names.

use knoggin_core::ops::{EmbeddingProgress, ModelState};
use knoggin_core::time::{MILLIS_PER_DAY, Timestamp};
use knoggin_core::{StoreId, UserId};
use knoggin_state::record::{ApiKey, StoreKind, StoreRecord};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::access::StoreRole;
use crate::error::LockReason;
use crate::host::{StoreState, StoreStatus};

/// `personal` or `app`.
#[derive(Debug, Clone, Copy, Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename = "StoreKind")]
pub(crate) enum Kind {
    Personal,
    App,
}

/// `active` or `deleted`.
#[derive(Debug, Clone, Copy, Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename = "StoreLifecycle")]
pub(crate) enum Status {
    Active,
    Deleted,
}

/// An account-level store record, not its memories.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = Store)]
#[ts(rename = "Store")]
pub(crate) struct StoreView {
    pub(crate) id: StoreId,
    pub(crate) kind: Kind,
    pub(crate) name: String,
    pub(crate) created_at: Timestamp,
    pub(crate) memory_count: u64,
    pub(crate) last_write_at: Option<Timestamp>,
    pub(crate) last_write_client: Option<String>,
    pub(crate) namespace_count: u64,
    pub(crate) status: Status,
    pub(crate) deleted_at: Option<Timestamp>,
    pub(crate) delete_after: Option<Timestamp>,
    /// This shared app was marked for deletion with its owner's account.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) deleted_with_owner: Option<bool>,
    /// Served by a container of its own on a server.
    pub(crate) isolated: bool,
    /// The size of the store's newest snapshot, in bytes.
    pub(crate) snapshot_bytes: u64,
    /// A shared app's own storage allowance and its usage; absent for any other store, and
    /// when shared apps have no cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) quota: Option<QuotaView>,
    /// What the caller is in the store.
    pub(crate) role: StoreRole,
    /// Shared with other people.
    pub(crate) shared: bool,
    /// The user the store sits under.
    pub(crate) owner: OwnerView,
    /// Who directly added the caller to the app, if anyone.
    pub(crate) added_by: Option<UserId>,
    /// The name of the person who added the caller, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) added_by_name: Option<String>,
    /// When the caller was directly added to the app, if applicable.
    pub(crate) added_at: Option<Timestamp>,
    /// `GET /v1/stores/{id}` of a shared app only: how many people are in it, the owner
    /// included.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) people: Option<u64>,
    /// On an owner's app overview, the configured allowance if it is shared.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) shared_app_limit: Option<u64>,
    /// On a shared app's overview, whether stopping sharing would exceed the owner's quota.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) unsharing_exceeds_quota: Option<bool>,
    /// On a shared app's overview, whether the allow-list stops its owner's keys.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) keys_stopped: Option<bool>,
    /// On the admin's store list, whether this app was deleted along with its owner
    /// and is still within its recovery period.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) recoverable_by_admin: Option<bool>,
}

/// The owner of a store.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = StoreOwner)]
#[ts(rename = "StoreOwner")]
pub(crate) struct OwnerView {
    pub(crate) id: UserId,
    /// The owner's name, or `null` when they gave none.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) name: Option<Option<String>>,
}

/// An account's storage allowance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = Quota)]
#[ts(rename = "Quota")]
pub(crate) struct QuotaView {
    /// The most the account may store, in bytes.
    pub(crate) limit_bytes: u64,
    /// What it stores now: the newest snapshot of each of its stores, the room reserved
    /// for them while they are written, and kept snapshots.
    pub(crate) used_bytes: u64,
}

impl StoreView {
    /// The record's view for someone who is `role` in it. `live_count` is the open store's
    /// memory count on the daemon; `shared_app_limit` is
    /// `limits.stored_bytes_per_shared_app`.
    pub(crate) fn new(
        r: &StoreRecord,
        role: StoreRole,
        soft_delete_days: u32,
        live_count: Option<u64>,
        shared_app_limit: Option<u64>,
    ) -> Self {
        Self {
            id: r.id,
            kind: match r.kind {
                StoreKind::Personal => Kind::Personal,
                StoreKind::App => Kind::App,
            },
            name: r.name.expose().clone(),
            created_at: Timestamp::from_millis(r.created_ms),
            memory_count: live_count.unwrap_or(r.memory_count),
            last_write_at: r.last_write_ms.map(Timestamp::from_millis),
            last_write_client: r.last_write_client.as_ref().map(|c| c.expose().clone()),
            namespace_count: r.namespace_count,
            status: if r.deleted_at_ms.is_some() {
                Status::Deleted
            } else {
                Status::Active
            },
            deleted_at: r.deleted_at_ms.map(Timestamp::from_millis),
            delete_after: r.deleted_at_ms.map(|t| delete_after(t, soft_delete_days)),
            deleted_with_owner: None,
            isolated: r.isolated,
            snapshot_bytes: r.snapshot_bytes,
            quota: shared_app_limit
                .filter(|_| r.shared)
                .map(|limit| QuotaView {
                    limit_bytes: limit,
                    used_bytes: r.used_bytes(),
                }),
            role,
            shared: r.shared,
            owner: OwnerView {
                id: r.user_id,
                name: None,
            },
            added_by: None,
            added_by_name: None,
            added_at: None,
            people: None,
            shared_app_limit: None,
            unsharing_exceeds_quota: None,
            keys_stopped: None,
            recoverable_by_admin: None,
        }
    }
}

/// The end of the undo period of a deletion at `at_ms`.
pub(crate) fn delete_after(at_ms: i64, soft_delete_days: u32) -> Timestamp {
    Timestamp::from_millis(at_ms.saturating_add(i64::from(soft_delete_days) * MILLIS_PER_DAY))
}

/// An API key, without its secret.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = ApiKey)]
#[ts(rename = "ApiKey")]
pub(crate) struct KeyView {
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) prefix: String,
    #[schema(value_type = Vec<String>, example = json!(["memory:read", "memory:write"]))]
    pub(crate) permissions: Vec<&'static str>,
    pub(crate) created_at: Timestamp,
    /// The person who made the key, or last rotated it.
    pub(crate) created_by: KeyMaker,
    pub(crate) expires_at: Timestamp,
    /// `YYYY-MM-DD`, or `null`.
    pub(crate) last_used_on: Option<String>,
    pub(crate) revoked_at: Option<Timestamp>,
    /// The app is shared and the key's maker is no longer its owner or an app admin:
    /// rotate the key.
    pub(crate) maker_left: bool,
}

/// The person who made or last rotated a key.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = KeyMaker)]
#[ts(rename = "KeyMaker")]
pub(crate) struct KeyMaker {
    pub(crate) id: UserId,
    /// Their name, or `null` when they gave none or their account is gone.
    pub(crate) name: Option<String>,
}

impl KeyView {
    /// `name` is the maker's; `maker_left` from [`crate::edge::EdgeState::maker_left`].
    pub(crate) fn new(k: &ApiKey, name: Option<String>, maker_left: bool) -> Self {
        Self {
            id: k.id,
            name: k.name.expose().clone(),
            prefix: k.prefix.clone(),
            permissions: k.permissions.iter().map(|p| p.as_str()).collect(),
            created_at: Timestamp::from_millis(k.created_ms),
            created_by: KeyMaker {
                id: k.created_by,
                name,
            },
            expires_at: Timestamp::from_millis(k.key_expires_ms),
            last_used_on: k.last_used_day.clone(),
            revoked_at: k.revoked_ms.map(Timestamp::from_millis),
            maker_left,
        }
    }
}

/// A new key and its secret, which only this answer carries.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = CreatedApiKey)]
#[ts(rename = "CreatedApiKey")]
pub(crate) struct CreatedKey {
    pub(crate) key: KeyView,
    /// `knoggin_live_...`.
    pub(crate) secret: String,
}

/// The body of `POST /v1/stores`.
#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields)]
#[schema(as = CreateStore)]
#[ts(rename = "CreateStore")]
pub(crate) struct CreateStore {
    pub(crate) name: String,
    /// Serve the app from a container of its own (a server only); `false` by default.
    #[ts(optional)]
    pub(crate) isolated: Option<bool>,
}

/// The body of `PATCH /v1/stores/{id}`: what to change.
#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields)]
#[schema(as = UpdateStore)]
#[ts(rename = "UpdateStore")]
pub(crate) struct UpdateStore {
    #[ts(optional)]
    pub(crate) name: Option<String>,
    /// Serve the app from a container of its own (a server only).
    #[ts(optional)]
    pub(crate) isolated: Option<bool>,
    /// Share the app with other people on this server, or stop (the owner only).
    #[ts(optional)]
    pub(crate) shared: Option<bool>,
}

/// One person of `GET /v1/stores/{id}/members`.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = Member)]
#[ts(rename = "Member")]
pub(crate) struct MemberView {
    pub(crate) user_id: UserId,
    pub(crate) name: Option<String>,
    pub(crate) email: Option<String>,
    pub(crate) role: StoreRole,
    pub(crate) joined_at: Timestamp,
    pub(crate) role_since: Timestamp,
    pub(crate) added_by: Option<UserId>,
    /// `active`, or `deleted` while the person's account is scheduled for deletion.
    pub(crate) status: &'static str,
}

/// The body of `POST /v1/stores/{id}/members`.
#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields)]
#[schema(as = AddMember)]
#[ts(rename = "AddMember")]
pub(crate) struct AddMember {
    /// The address the person signs in with.
    pub(crate) email: String,
    /// `admin`, `editor` or `viewer`.
    pub(crate) role: String,
}

/// The body of `PATCH /v1/stores/{id}/members/{userId}`.
#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields)]
#[schema(as = ChangeMember)]
#[ts(rename = "ChangeMember")]
pub(crate) struct ChangeMember {
    /// `admin`, `editor` or `viewer`.
    pub(crate) role: String,
}

/// The body of `POST /v1/stores/{id}/owner`.
#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[schema(as = HandOver)]
#[ts(rename = "HandOver")]
pub(crate) struct HandOver {
    /// The person who becomes the owner: an app admin of the app (a server admin may name
    /// anyone in it).
    pub(crate) user_id: UserId,
}

/// One entry of `GET /v1/stores/{id}/changes`.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = AppChange)]
#[ts(rename = "AppChange")]
pub(crate) struct ChangeView {
    pub(crate) id: Uuid,
    pub(crate) at: Timestamp,
    /// The person who did it; `null` for the system and for a key.
    pub(crate) actor: Option<UserId>,
    /// The key that did it.
    pub(crate) actor_key: Option<Uuid>,
    /// A server admin who is not in the app did it.
    pub(crate) as_server_admin: bool,
    /// `sharing_on`, `sharing_off`, `member_added`, `member_role_changed`,
    /// `member_removed`, `member_left`, `owner_changed`, `key_created`, `key_rotated`,
    /// `key_revoked`, `app_renamed`, `app_deleted`, `app_undeleted`, and the snapshot and
    /// restore actions.
    pub(crate) action: &'static str,
    /// The person it was done to.
    pub(crate) subject: Option<UserId>,
    /// What changed: a key's name, the old and new role or name.
    #[schema(value_type = Option<Object>)]
    pub(crate) detail: Option<serde_json::Value>,
}

/// The body of `POST /v1/stores/{id}/keys`.
#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[schema(as = CreateApiKey)]
#[ts(rename = "CreateApiKey")]
pub(crate) struct CreateKey {
    pub(crate) name: String,
    /// `["memory:read"]`, both memory permissions (the default), or both and
    /// `snapshots:manage` (rename, keep, delete and restore the store's snapshots).
    pub(crate) permissions: Option<Vec<String>>,
    /// 1 up to `keyMaxDays` of the session; 90 by default, or `keyMaxDays` when lower.
    pub(crate) expires_in_days: Option<u32>,
}

/// The optional body of a rotation.
#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[schema(as = RotateApiKey)]
#[ts(rename = "RotateApiKey")]
pub(crate) struct RotateKey {
    /// 1 up to `keyMaxDays` of the session; by default the old key's own lifetime.
    pub(crate) expires_in_days: Option<u32>,
}

/// The body of `DELETE /v1/account`.
#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields)]
#[schema(as = DeleteAccount)]
#[ts(rename = "DeleteAccount")]
pub(crate) struct DeleteAccount {
    /// Exactly `delete my data`.
    pub(crate) confirm: String,
}

/// The answer of `DELETE /v1/account`.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = AccountDeleted)]
#[ts(rename = "AccountDeleted")]
pub(crate) struct AccountDeleted {
    pub(crate) deleted_at: Timestamp,
    pub(crate) delete_after: Timestamp,
}

/// What removal would do to one shared app owned by the person.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = SharedAppRemoval)]
#[ts(rename = "SharedAppRemoval")]
pub(crate) struct SharedAppRemoval {
    pub(crate) id: StoreId,
    pub(crate) name: String,
    /// The person who would take over, or `null` when the app is scheduled for deletion.
    pub(crate) successor: Option<OwnerView>,
}

/// `GET /healthz`.
#[derive(Serialize, ToSchema, ts_rs::TS)]
pub(crate) struct Health {
    pub(crate) status: &'static str,
    pub(crate) version: String,
}

/// `GET /readyz`.
#[derive(Serialize, ToSchema, ts_rs::TS)]
pub(crate) struct Ready {
    pub(crate) status: &'static str,
}

/// The identity provider, when sign-in is on.
#[derive(Serialize, ToSchema, ts_rs::TS)]
pub(crate) struct Provider {
    pub(crate) name: String,
}

/// The user of a session answer.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = SessionUser)]
#[ts(rename = "SessionUser")]
pub(crate) struct SessionUser {
    pub(crate) id: UserId,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) name: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) email: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) is_admin: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) deleted_at: Option<Option<Timestamp>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) delete_after: Option<Option<Timestamp>>,
}

/// The credential of a session answer.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = SessionCredential)]
#[ts(rename = "SessionCredential")]
pub(crate) struct SessionCredential {
    /// `session`, `oauth`, `api_key`, `local` or `none`.
    pub(crate) kind: &'static str,
    #[schema(value_type = Vec<String>)]
    pub(crate) permissions: Vec<&'static str>,
    pub(crate) store_id: Option<StoreId>,
    /// An API key only: when it stops working.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) expires_at: Option<Timestamp>,
    /// An API key only: the app its store is, or `null` for a personal store.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) app: Option<Option<SessionApp>>,
    /// An API key only: `true` when the app is shared and the person who made the key is
    /// no longer its owner or an admin of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) maker_left: Option<bool>,
}

/// The app an API key's store is.
#[derive(Clone, Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "SessionApp")]
pub(crate) struct SessionApp {
    /// The app's name.
    pub(crate) name: String,
    /// Whether the app is shared with other people.
    pub(crate) shared: bool,
}

/// `GET /v1/session`.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = Session)]
#[ts(rename = "Session")]
pub(crate) struct SessionView {
    /// `local` or `server`.
    pub(crate) mode: &'static str,
    /// `none` or `oauth`.
    pub(crate) auth: &'static str,
    pub(crate) version: String,
    pub(crate) source_url: String,
    pub(crate) docs_url: String,
    /// `server.public_url`, else the daemon's fixed address; `null` on a daemon whose fixed
    /// listener is off, where agents on the machine need no address.
    pub(crate) public_url: Option<String>,
    /// `<publicUrl>/mcp`, `null` with it.
    pub(crate) mcp_url: Option<String>,
    pub(crate) signed_in: bool,
    /// `expired`, `account_removed`, `not_allowed`, or `wrong_address` for an access token
    /// made for another of this server's addresses, when a credential was refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) signed_out_reason: Option<&'static str>,
    pub(crate) provider: Option<Provider>,
    pub(crate) user: Option<SessionUser>,
    pub(crate) credential: Option<SessionCredential>,
    pub(crate) personal_store_id: Option<StoreId>,
    pub(crate) soft_delete_days: u32,
    pub(crate) retention_days: u32,
    /// The longest lifetime, in days, that a new or rotated API key may get.
    pub(crate) key_max_days: u32,
    pub(crate) idle_seconds: Option<u64>,
    pub(crate) web_sign_in: bool,
    /// The storage allowance of the caller's own account (an API key's: its store's), and
    /// its usage; `null` when no cap applies or nobody is signed in.
    pub(crate) quota: Option<QuotaView>,
}

/// `parked`, `waking`, `ready` or `locked`.
#[derive(Debug, Clone, Copy, Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename = "StoreState")]
pub(crate) enum StoreStateView {
    Parked,
    Waking,
    Ready,
    Locked,
}

/// `GET /v1/stores/{id}/status`.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = StoreStatus)]
#[ts(rename = "StoreStatus")]
pub(crate) struct StoreStatusView {
    pub(crate) state: StoreStateView,
    #[schema(value_type = Option<String>)]
    pub(crate) locked_reason: Option<&'static str>,
    pub(crate) full: bool,
    pub(crate) model: Option<ModelState>,
    pub(crate) embedding: Option<EmbeddingProgress>,
    /// The store's last restore; `null` when it has none.
    pub(crate) restore: Option<super::snapshots::RestoreView>,
    pub(crate) forget_cleanup: super::snapshots::ForgetCleanup,
}

impl StoreStatusView {
    pub(crate) fn new(status: &StoreStatus, model: Option<ModelState>) -> Self {
        let (state, locked_reason) = match status.state {
            StoreState::Parked => (StoreStateView::Parked, None),
            StoreState::Waking => (StoreStateView::Waking, None),
            StoreState::Ready => (StoreStateView::Ready, None),
            StoreState::Locked(r) => (StoreStateView::Locked, Some(LockReason::as_str(r))),
        };
        Self {
            state,
            locked_reason,
            full: status.full,
            model,
            embedding: status.embedding,
            restore: None,
            forget_cleanup: Default::default(),
        }
    }
}

/// `{ state, since }` of a user's container.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerView {
    /// `active` or `parked`.
    pub(crate) state: &'static str,
    pub(crate) since: Option<Timestamp>,
}

/// One user of `GET /v1/users`.
#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = User)]
#[ts(rename = "User")]
pub(crate) struct UserView {
    pub(crate) id: UserId,
    pub(crate) name: Option<String>,
    pub(crate) email: Option<String>,
    pub(crate) is_admin: bool,
    pub(crate) created_at: Timestamp,
    pub(crate) last_active_on: Option<String>,
    pub(crate) app_count: u64,
    pub(crate) container: ContainerView,
    pub(crate) deleted_at: Option<Timestamp>,
    /// `self`, `admin` or `null`.
    pub(crate) deleted_by: Option<&'static str>,
    pub(crate) delete_after: Option<Timestamp>,
}
