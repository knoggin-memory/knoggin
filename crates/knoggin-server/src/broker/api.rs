// SPDX-License-Identifier: AGPL-3.0-only
//! The bodies of the broker's routes, shared by the broker and
//! the container's `RouterBackend` so that the two ends cannot drift, and the broker's
//! error codes.

use std::collections::BTreeMap;
use std::fmt;

use knoggin_core::snapshot::SnapshotName;
use knoggin_http::error::Code;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;
use zeroize::Zeroizing;

/// The authoritative wait state after a snapshot commit.
pub(crate) const FORGET_REBASE: &str = "x-knoggin-forget-rebase";

/// Paths of the broker's routes.
pub mod paths {
    use knoggin_core::StoreId;

    /// `POST` [`super::OpenRequest`], answers [`super::OpenAnswer`].
    pub const OPEN: &str = "/internal/v1/stores/{store_id}/open";
    /// Refreshes the download links for one open.
    pub const REFRESH: &str = "/internal/v1/stores/{store_id}/open/refresh";
    /// Confirms that an uncommitted upload recovered at open authenticated.
    pub const OPENED: &str = "/internal/v1/stores/{store_id}/opened";
    /// `POST` [`super::SnapshotsRequest`], answers [`super::UploadLink`].
    pub const SNAPSHOTS: &str = "/internal/v1/stores/{store_id}/snapshots";
    /// `POST` [`super::CommitRequest`].
    pub const COMMIT: &str = "/internal/v1/stores/{store_id}/snapshots/{sequence}/commit";
    /// Confirms the committed object that satisfies an explicit full-copy request.
    pub const FULL_COPY: &str = "/internal/v1/stores/{store_id}/full-copy";
    /// Records a failed full-copy PUT for the current store holder.
    pub const FULL_COPY_WRITE_FAILED: &str =
        "/internal/v1/stores/{store_id}/full-copy/write-failed";
    /// A holder reports that its system store call returned.
    pub const SYSTEM_JOB_FINISHED: &str = "/internal/v1/system-jobs/{job}/finished";
    /// A worker claims its bound job before opening the store.
    pub const SYSTEM_JOB_START: &str = "/internal/v1/system-jobs/{job}/start/{store}";

    /// `POST` [`super::RoomRequest`], answers [`super::RoomAnswer`].
    pub const ROOM: &str = "/internal/v1/stores/{store_id}/room";
    /// `POST` [`super::RestoreFailedRequest`]: a restore's snapshot cannot be used.
    pub const RESTORE_FAILED: &str = "/internal/v1/stores/{store_id}/restore-failed";
    /// `POST`, no body: the container has saved and leaves.
    pub const PARKED: &str = "/internal/v1/parked";
    /// `GET` and `PUT` `<prefix><object key>`, one host only.
    pub const BLOB_PREFIX: &str = "/internal/v1/blob/";

    /// The `open` path of one store.
    pub fn open(store: StoreId) -> String {
        format!("/internal/v1/stores/{store}/open")
    }

    /// The download refresh path of one store.
    pub fn refresh(store: StoreId) -> String {
        format!("/internal/v1/stores/{store}/open/refresh")
    }

    /// The recovery confirmation path of one store.
    pub fn opened(store: StoreId) -> String {
        format!("/internal/v1/stores/{store}/opened")
    }

    /// The `snapshots` path of one store.
    pub fn snapshots(store: StoreId) -> String {
        format!("/internal/v1/stores/{store}/snapshots")
    }

    /// Records the full copy selected for an explicit request.
    pub fn full_copy(store: StoreId) -> String {
        format!("/internal/v1/stores/{store}/full-copy")
    }

    /// Reports a failure to write a standalone object.
    pub fn full_copy_write_failed(store: StoreId) -> String {
        format!("/internal/v1/stores/{store}/full-copy/write-failed")
    }

    /// Reports that a system store operation returned.
    pub fn system_job_finished(job: uuid::Uuid) -> String {
        format!("/internal/v1/system-jobs/{job}/finished")
    }

    pub(crate) fn system_job_start(job: uuid::Uuid, store: StoreId) -> String {
        format!("/internal/v1/system-jobs/{job}/start/{store}")
    }

    /// The `room` path of one store.
    pub fn room(store: StoreId) -> String {
        format!("/internal/v1/stores/{store}/room")
    }

    /// The `restore-failed` path of one store.
    pub fn restore_failed(store: StoreId) -> String {
        format!("/internal/v1/stores/{store}/restore-failed")
    }

    /// The `commit` path of one snapshot.
    pub fn commit(store: StoreId, sequence: u64) -> String {
        format!("/internal/v1/stores/{store}/snapshots/{sequence}/commit")
    }
}

/// A generation and a sequence: a snapshot name in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NameParts {
    /// The lease generation.
    pub generation: u64,
    /// The sequence within it.
    pub sequence: u64,
}

impl From<SnapshotName> for NameParts {
    fn from(name: SnapshotName) -> Self {
        Self {
            generation: name.generation(),
            sequence: name.sequence(),
        }
    }
}

impl TryFrom<NameParts> for SnapshotName {
    type Error = knoggin_core::snapshot::NameError;

    fn try_from(parts: NameParts) -> Result<Self, Self::Error> {
        Self::new(parts.generation, parts.sequence)
    }
}

/// The body of `open`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpenRequest {
    /// The container requires and can read the chain open answer.
    #[serde(default)]
    pub chain_open: bool,
    /// The newest snapshot below this name, because this one could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<NameParts>,
}

/// The open and point to refresh or confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpenPoint {
    /// The first sequence of this open.
    pub next_sequence: u64,
    /// The point the open picked.
    pub tip: NameParts,
}

/// A restore on the link: in `open`'s answer the one handed out, in a commit the one it
/// completes. Only a commit naming the record's unfinished restore by `id` completes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RestoreLink {
    /// The restore's ID.
    pub id: Uuid,
    /// `<generation>-<sequence>` of the snapshot it loads.
    pub from: String,
}

/// The body of `restore-failed`: the restore an open handed out, and why its snapshot
/// cannot be used (`snapshot_unreadable`, `out_of_memory`, `format_too_new`,
/// `key_unavailable`; any other is stored as `unknown`). The restore ends as failed and
/// the next open hands out the store's newest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RestoreFailedRequest {
    /// The restore's ID.
    pub id: Uuid,
    /// A `snake_case` reason, at most 32 characters.
    pub reason: String,
}

/// A data key as base64url text, wiped on drop and never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct KeyText(pub Zeroizing<String>);

impl fmt::Debug for KeyText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl Serialize for KeyText {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for KeyText {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(Zeroizing::new(String::deserialize(d)?)))
    }
}

/// The answer of `open`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenAnswer {
    /// The lease's generation: every snapshot of this open carries it.
    pub generation: u64,
    /// One more than the highest sequence already stored under that generation, or 1.
    pub next_sequence: u64,
    /// A new data key for the snapshots of this open, base64url without padding.
    pub data_key: KeyText,
    /// The wrapped data key, base64url without padding.
    pub wrapped_key: String,
    /// The master key that wrapped it.
    pub kek_id: String,
    /// The read key supplied by the first header of each generation in the path.
    pub keys: Vec<GenerationKey>,
    /// Write a new full copy after loading this path.
    pub rebase: bool,
    /// Whether this broker allows a forget to commit before its full copy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deferred_forget: bool,
    /// The host confirms this path if it authenticates. It can then be an undo point.
    #[serde(default)]
    pub confirm_recovered: bool,
    /// The snapshot is a restore's target: its ID, which the restore's commit names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<RestoreLink>,
    /// The record's forget counter: the store's counter is raised to it at open (one more
    /// on a restore), so it never goes back.
    #[serde(default)]
    pub forget_epoch: u64,
    /// The limit of the store's account; absent when no cap applies. With a limit the
    /// container reserves room (`room`) before it accepts a client write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_limit_bytes: Option<u64>,
    /// Full copy followed by its changes, empty for a new store.
    pub chain: Vec<ChainLink>,
}

/// One data key on the path. A header that gives no usable key yields `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationKey {
    /// The generation that owns the key.
    pub generation: u64,
    /// The data key, if it can be read from its header.
    pub read_key: Option<KeyText>,
}

/// A snapshot to download and its signed link.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainLink {
    /// Its generation.
    pub generation: u64,
    /// Its sequence.
    pub sequence: u64,
    /// The point this change applies to. Absent for a full copy.
    pub prev: Option<NameParts>,
    /// When the signed download stops working, in milliseconds since the epoch.
    pub expires_ms: i64,
    /// Its size in the bucket.
    pub size_bytes: u64,
    /// The signed address. Secret until it expires.
    pub url: String,
    /// Headers to send with it.
    pub headers: BTreeMap<String, String>,
}

impl fmt::Debug for ChainLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChainLink")
            .field("generation", &self.generation)
            .field("sequence", &self.sequence)
            .field("size_bytes", &self.size_bytes)
            .finish_non_exhaustive()
    }
}

/// The body of `snapshots`: ask for a create-only upload link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SnapshotsRequest {
    /// The sequence; the generation is the lease's.
    pub sequence: u64,
    /// The point to extend, or no predecessor for a full copy.
    #[serde(default)]
    pub prev: Option<NameParts>,
    /// The exact length of the sealed file.
    pub size_bytes: u64,
}

/// The body of `room`: reserve up to this many more bytes for the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoomRequest {
    /// At most [`MAX_ROOM_BYTES`].
    pub bytes: u64,
}

/// The most one `room` call may ask for.
pub const MAX_ROOM_BYTES: u64 = 64 << 20;

/// The answer of `room`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomAnswer {
    /// What was granted: the bytes asked for, less what would put the account over its
    /// limit.
    pub granted_bytes: u64,
    /// The account's usage after the grant.
    pub used_bytes: u64,
    /// The account's limit.
    pub limit_bytes: u64,
}

/// The answer of `snapshots`: send it exactly as given.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadLink {
    /// `PUT`.
    pub method: String,
    /// The signed address. Secret until it expires.
    pub url: String,
    /// Signed headers, `Content-Length` and `If-None-Match: *` among them.
    pub headers: BTreeMap<String, String>,
    /// RFC 3339.
    pub expires_at: String,
}

impl fmt::Debug for UploadLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadLink")
            .field("method", &self.method)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// The standalone point selected by the holder while still under its save lock.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FullCopyProof {
    pub request: Uuid,
    pub name: NameParts,
}

/// The body of `commit`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommitRequest {
    /// Memories in every phase.
    pub memory_count: u64,
    /// Namespaces.
    pub namespace_count: u64,
    /// RFC 3339; only when the store was written since this open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_write_at: Option<String>,
    /// The client of that write, at most 64 characters. Sensitive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_write_client: Option<String>,
    /// The predecessor in the linked object name.
    #[serde(default)]
    pub prev: Option<NameParts>,
    /// The file's length.
    pub size_bytes: u64,
    /// The restore this open loaded, until a commit succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored: Option<RestoreLink>,
    /// The store's forget counter in this snapshot.
    #[serde(default)]
    pub forget_epoch: u64,
    /// Room to keep reserved after this commit: the growth since the snapshot was encoded
    /// and the vectors still pending. The broker keeps at most what was reserved before.
    #[serde(default)]
    pub keep_bytes: u64,
}

impl fmt::Debug for CommitRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommitRequest")
            .field("memory_count", &self.memory_count)
            .field("namespace_count", &self.namespace_count)
            .field("size_bytes", &self.size_bytes)
            .field("restored", &self.restored)
            .field("forget_epoch", &self.forget_epoch)
            .field("keep_bytes", &self.keep_bytes)
            .finish_non_exhaustive()
    }
}

/// The code of a broker error: the REST codes plus `lease_lost`, which exists only on
/// this link and never reaches a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerCode {
    /// A code of the REST API.
    Api(Code),
    /// The caller does not hold the lease: it stops at once and exits without writing.
    LeaseLost,
}

impl BrokerCode {
    /// The code as written on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Api(code) => code.as_str(),
            Self::LeaseLost => "lease_lost",
        }
    }
}

/// A full copy or change with this name already occupies the sequence.
pub const NAME_TAKEN: &str = "name_taken";

/// The broker requires a full copy at this point.
pub const REBASE_REQUIRED: &str = "rebase_required";

/// On a quota answer with a fenced, uncommitted change, allowing a standalone retry.
pub const COMMIT_REJECTED: &str = "knoggin-commit-rejected";

/// The reason of a 429 when the hourly upload budget is used up.
pub const UPLOAD_BUDGET: &str = "upload_budget";

/// The reason of a 409 `conflict` on a commit that completes a restore the record no
/// longer waits for (cancelled or replaced): the container drops that store unsaved.
pub const RESTORE_CHANGED: &str = "restore_changed";

/// The error body of a broker answer, as the container reads it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ErrorEnvelope {
    /// The error.
    pub error: ErrorBody,
}

/// The fields of a broker error the container acts on.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ErrorBody {
    /// The code.
    pub code: String,
    /// The reason, on `store_locked` and on `rate_limited` for the upload budget.
    #[serde(default)]
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_names_are_the_specified_ones() {
        let answer = OpenAnswer {
            generation: 3,
            next_sequence: 1,
            data_key: KeyText(Zeroizing::new("k".into())),
            wrapped_key: "w".into(),
            kek_id: "local:1".into(),
            keys: vec![GenerationKey {
                generation: 2,
                read_key: Some(KeyText(Zeroizing::new("r".into()))),
            }],
            rebase: true,
            deferred_forget: true,
            confirm_recovered: false,
            restore: Some(RestoreLink {
                id: Uuid::nil(),
                from: "0000000002-0000000005".into(),
            }),
            forget_epoch: 4,
            quota_limit_bytes: Some(256 << 20),
            chain: vec![ChainLink {
                generation: 2,
                sequence: 5,
                size_bytes: 10,
                prev: None,
                expires_ms: 123,
                url: "https://x".into(),
                headers: BTreeMap::new(),
            }],
        };
        let json = serde_json::to_value(&answer).unwrap();
        assert_eq!(json["nextSequence"], 1);
        assert_eq!(json["dataKey"], "k");
        assert_eq!(json["wrappedKey"], "w");
        assert_eq!(json["kekId"], "local:1");
        assert_eq!(json["keys"][0]["readKey"], "r");
        assert_eq!(json["forgetEpoch"], 4);
        assert_eq!(json["quotaLimitBytes"], 256 << 20);
        assert_eq!(json["chain"][0]["sizeBytes"], 10);
        assert_eq!(json["restore"]["from"], "0000000002-0000000005");
        assert_eq!(json["restore"]["id"], Uuid::nil().to_string());
        assert_eq!(serde_json::from_value::<OpenAnswer>(json).unwrap(), answer);
        assert!(!format!("{answer:?}").contains("https://x"));
        let commit: CommitRequest = serde_json::from_str(
            r#"{"memoryCount":1,"namespaceCount":2,"lastWriteAt":"2026-11-23T10:15:30.123Z",
                "lastWriteClient":"c","sizeBytes":3,
                "restored":{"id":"00000000-0000-0000-0000-000000000000","from":"0000000001-0000000002"}}"#,
        )
        .unwrap();
        assert_eq!(
            commit.restored,
            Some(RestoreLink {
                id: Uuid::nil(),
                from: "0000000001-0000000002".into()
            })
        );
        assert_eq!(commit.keep_bytes, 0, "absent is nothing kept");
        assert_eq!(
            serde_json::to_value(RoomAnswer {
                granted_bytes: 1,
                used_bytes: 2,
                limit_bytes: 3
            })
            .unwrap(),
            serde_json::json!({"grantedBytes": 1, "usedBytes": 2, "limitBytes": 3})
        );
        assert!(serde_json::from_str::<RoomRequest>(r#"{"bytes":1,"x":2}"#).is_err());
        assert!(serde_json::from_str::<SnapshotsRequest>(r#"{"sequence":1}"#).is_err());
        assert_eq!(
            serde_json::to_value(OpenRequest {
                chain_open: true,
                after: Some(NameParts {
                    generation: 1,
                    sequence: 2
                })
            })
            .unwrap(),
            serde_json::json!({"chainOpen": true, "after": {"generation": 1, "sequence": 2}})
        );
        assert_eq!(BrokerCode::LeaseLost.as_str(), "lease_lost");
        assert_eq!(
            BrokerCode::Api(Code::StoreDeleting).as_str(),
            "store_deleting"
        );
    }
}
