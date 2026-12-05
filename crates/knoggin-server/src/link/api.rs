// SPDX-License-Identifier: AGPL-3.0-only
//! The bodies of the container's routes that a router calls: `hello`, `claim`, `park`,
//! `status` and the store call, and the route paths. The router builds them, the container answers them; both sides use these
//! types so that they agree. The broker's bodies belong to the broker.

use knoggin_core::StoreId;
use knoggin_core::ops::ModelState;
use knoggin_http::error::LockReason;
use knoggin_state::record::{ParkReason, Slot};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The versions of the internal protocol this build speaks: the current one and, once
/// there is one, the one before.
pub const PROTOCOLS: &[u32] = &[2];

/// The highest version both sides speak, or `None`: a router stops such a container.
pub fn shared_protocol(theirs: &[u32]) -> Option<u32> {
    PROTOCOLS
        .iter()
        .copied()
        .filter(|v| theirs.contains(v))
        .max()
}

/// Paths of the container's internal routes.
pub mod paths {
    /// `GET`, with `?nonce=<64 hex>`; no `Authorization`.
    pub const HELLO: &str = "/internal/v1/hello";
    /// `POST` [`super::ClaimRequest`].
    pub const CLAIM: &str = "/internal/v1/claim";
    /// `POST` [`super::ParkRequest`]; answers 202.
    pub const PARK: &str = "/internal/v1/park";
    /// `GET`, optionally `?store=<store id>`; answers [`super::StatusAnswer`].
    pub const STATUS: &str = "/internal/v1/status";
    /// `POST` [`super::StoreCall`]; answers [`super::StoreCallAnswer`].
    pub const STORE: &str = "/internal/v1/store";
    /// `GET` for one admission on this worker. 200 means active, 204 means settled.
    pub(crate) const SYSTEM_JOB: &str = "/internal/v1/system-jobs/{job}/{store}";

    pub(crate) fn system_job(job: uuid::Uuid, store: knoggin_core::StoreId) -> String {
        format!("/internal/v1/system-jobs/{job}/{store}")
    }
    /// The value of `Knoggin-Internal-Status` on the 503 of a parking container.
    pub const PARKING: &str = "parking";
}

/// The answer of `hello`. The router derives the launch secret from the container ID in
/// its own record, refuses an answer whose `container_id` differs, and checks `proof`
/// against the certificate of the same connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloAnswer {
    /// The container's ID.
    pub container_id: Uuid,
    /// The release version of its build.
    pub build: String,
    /// The protocol versions it speaks.
    pub protocols: Vec<u32>,
    /// The model state.
    pub model: ModelState,
    /// Whether it runs in test mode; a router stops a container whose mode differs.
    pub test_mode: bool,
    /// Lower-case hex HMAC over `knoggin-hello-v1`, the nonce and the certificate's SHA-256.
    pub proof: String,
    /// Start-check warnings: `cluster_api_reachable`, `metadata_reachable`, `swap_enabled`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// The body of `claim`. From then on the container serves this slot only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimRequest {
    /// The slot: a user's own container, or one isolated or shared app's.
    pub slot: Slot,
    /// The lease generation; every snapshot name carries it.
    pub generation: u64,
    /// What the container would otherwise read from a config file.
    pub settings: ClaimSettings,
}

/// The settings a container gets in its claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimSettings {
    /// `containers.idle_seconds`.
    pub idle_seconds: u64,
    /// `containers.memory_mib` in bytes; the memory budget follows from it.
    pub memory_limit_bytes: u64,
    /// `server.public_url`.
    pub public_url: String,
    /// `source_url`.
    pub source_url: String,
    /// The store layer's limits.
    pub limits: ClaimLimits,
}

/// The store layer's limits in a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimLimits {
    /// `limits.body_bytes`.
    pub body_bytes: u64,
    /// `limits.request_timeout_ms`.
    pub request_timeout_ms: u64,
    /// `limits.store_concurrency`.
    pub store_concurrency: u64,
}

/// The body of `park`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParkRequest {
    /// Why.
    pub reason: ParkReason,
}

/// The body of the store call: one verb on one store of the claimed slot. Nothing else in
/// the container pauses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StoreCall {
    /// The store.
    pub store_id: StoreId,
    /// What to do.
    pub verb: StoreVerb,
}

/// What a store call does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreVerb {
    /// Saves an open store with unsaved changes now and waits for the commit; otherwise
    /// nothing.
    Save,
    /// Saves, then closes that one store.
    Close,
    /// Opens the store through the broker, as a request would.
    Open,
    /// Opens the store and writes a full copy when a rule asks for one.
    Compact,
}

impl StoreVerb {
    /// How long the router waits for the answer: 10 seconds for `save` and `close`, 150
    /// for `open` and `compact`.
    pub fn limit(self) -> std::time::Duration {
        std::time::Duration::from_secs(match self {
            Self::Save | Self::Close => 10,
            Self::Open | Self::Compact => 150,
        })
    }
}

/// Where a store stands after a store call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreCallState {
    /// Open in the container.
    Open,
    /// Not open in the container.
    Closed,
    /// It could not be opened; `reason` says why.
    Locked,
}

/// The answer of the store call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreCallAnswer {
    /// Where the store stands.
    pub state: StoreCallState,
    /// The newest snapshot of the store this container committed, if any.
    pub committed: Option<crate::broker::api::NameParts>,
    /// For `locked`: the lock reason.
    pub reason: Option<LockReason>,
}

/// Where a container stands, in its `status` answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerPhase {
    /// In the pool: no slot.
    Ready,
    /// Serves its slot.
    Claimed,
    /// Running the park sequence.
    Parking,
}

/// The answer of `status`. Reading it never counts as activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusAnswer {
    /// Ready, claimed or parking.
    pub state: ContainerPhase,
    /// The slot it was claimed for; `None` in the pool.
    pub slot: Option<Slot>,
    /// The claim's generation; `None` in the pool.
    pub generation: Option<u64>,
    /// The release version of its build.
    pub build: String,
    /// Whole seconds since a request that counts as activity last started or finished;
    /// 0 while one is in flight.
    pub idle_seconds: u64,
    /// The model state.
    pub model: ModelState,
    /// The open stores.
    pub stores: Vec<StoreReport>,
    /// Stores being loaded.
    pub opening: Vec<StoreId>,
    /// Stores that failed to open.
    pub locks: Vec<StoreLock>,
    /// Snapshot writes that failed since the process started.
    pub snapshot_failures: u64,
    /// Running totals since the process started.
    pub counters: Counters,
}

/// One open store in a `status` answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreReport {
    /// The store.
    pub store_id: StoreId,
    /// Memories in every phase.
    pub memory_count: u64,
    /// The engine's size estimate.
    pub estimated_bytes: u64,
    /// Has changes no snapshot holds yet.
    pub unsaved: bool,
    /// The sequence of the last snapshot written in this open.
    pub last_sequence: u64,
    /// Memories waiting to be embedded.
    pub pending_embeddings: u64,
    /// Memories that can hold a vector.
    pub total_embeddable: u64,
    /// Refused a write for the budget, or served for reading only.
    pub full: bool,
}

/// One store that failed to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreLock {
    /// The store.
    pub store_id: StoreId,
    /// Why.
    pub reason: LockReason,
}

/// Running totals of one container. The router adds them up with saturating arithmetic.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Counters {
    /// Store requests.
    pub requests: u64,
    /// Texts embedded.
    pub embed_count: u64,
    /// Time spent embedding.
    pub embed_millis: u64,
    /// Snapshots written.
    pub snapshot_count: u64,
    /// Time spent writing them.
    pub snapshot_millis: u64,
    /// Bytes written.
    pub snapshot_bytes: u64,
}

impl Counters {
    /// `self + other`, each field saturating.
    pub fn saturating_add(self, other: Self) -> Self {
        Self {
            requests: self.requests.saturating_add(other.requests),
            embed_count: self.embed_count.saturating_add(other.embed_count),
            embed_millis: self.embed_millis.saturating_add(other.embed_millis),
            snapshot_count: self.snapshot_count.saturating_add(other.snapshot_count),
            snapshot_millis: self.snapshot_millis.saturating_add(other.snapshot_millis),
            snapshot_bytes: self.snapshot_bytes.saturating_add(other.snapshot_bytes),
        }
    }

    /// `self - other`, each field saturating at 0.
    pub fn saturating_sub(self, other: Self) -> Self {
        Self {
            requests: self.requests.saturating_sub(other.requests),
            embed_count: self.embed_count.saturating_sub(other.embed_count),
            embed_millis: self.embed_millis.saturating_sub(other.embed_millis),
            snapshot_count: self.snapshot_count.saturating_sub(other.snapshot_count),
            snapshot_millis: self.snapshot_millis.saturating_sub(other.snapshot_millis),
            snapshot_bytes: self.snapshot_bytes.saturating_sub(other.snapshot_bytes),
        }
    }
}

#[cfg(test)]
mod tests {
    use knoggin_core::ops::ModelStatus;

    use super::*;

    fn model() -> ModelState {
        ModelState {
            state: ModelStatus::Ready,
            identity: "fake-64".into(),
            name: "Fake".into(),
            bytes_done: None,
            bytes_total: None,
            reason: None,
        }
    }

    #[test]
    fn field_names_are_the_specified_ones() {
        let claim = ClaimRequest {
            slot: Slot::User(knoggin_core::UserId::from_uuid(Uuid::nil())),
            generation: 7,
            settings: ClaimSettings {
                idle_seconds: 600,
                memory_limit_bytes: 1 << 30,
                public_url: "https://m.example".into(),
                source_url: "https://src.example".into(),
                limits: ClaimLimits {
                    body_bytes: 10,
                    request_timeout_ms: 20,
                    store_concurrency: 30,
                },
            },
        };
        let json = serde_json::to_value(&claim).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "slot": { "user": "00000000-0000-0000-0000-000000000000" },
                "generation": 7,
                "settings": {
                    "idleSeconds": 600, "memoryLimitBytes": 1_073_741_824u64,
                    "publicUrl": "https://m.example", "sourceUrl": "https://src.example",
                    "limits": {"bodyBytes": 10, "requestTimeoutMs": 20, "storeConcurrency": 30}
                }
            })
        );
        assert_eq!(serde_json::from_value::<ClaimRequest>(json).unwrap(), claim);
        let park: ParkRequest = serde_json::from_str(r#"{"reason":"restore"}"#).unwrap();
        assert_eq!(park.reason, ParkReason::Restore);
        let park: ParkRequest = serde_json::from_str(r#"{"reason":"moved"}"#).unwrap();
        assert_eq!(park.reason, ParkReason::Moved);
        let status = StatusAnswer {
            state: ContainerPhase::Claimed,
            slot: Some(Slot::Store(StoreId::from_uuid(Uuid::nil()))),
            generation: Some(3),
            build: "0.1.0".into(),
            idle_seconds: 0,
            model: model(),
            stores: vec![],
            opening: vec![],
            locks: vec![StoreLock {
                store_id: StoreId::from_uuid(Uuid::nil()),
                reason: LockReason::OutOfMemory,
            }],
            snapshot_failures: 1,
            counters: Counters::default(),
        };
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["state"], "claimed");
        assert_eq!(
            json["slot"],
            serde_json::json!({ "store": "00000000-0000-0000-0000-000000000000" })
        );
        assert_eq!(json["locks"][0]["reason"], "out_of_memory");
        assert_eq!(json["model"]["state"], "ready");
        assert!(json["counters"].get("snapshotBytes").is_some());
        assert_eq!(
            serde_json::from_value::<StatusAnswer>(json).unwrap(),
            status
        );
        let hello = HelloAnswer {
            container_id: Uuid::nil(),
            build: "0.1.0".into(),
            protocols: vec![2],
            model: model(),
            test_mode: true,
            proof: "ab".into(),
            warnings: vec![],
        };
        let json = serde_json::to_value(&hello).unwrap();
        assert_eq!(json["containerId"], "00000000-0000-0000-0000-000000000000");
        assert_eq!(json["testMode"], true);
        // No warnings: the field is left out, as an older build sends it.
        assert!(json.get("warnings").is_none());
        assert_eq!(serde_json::from_value::<HelloAnswer>(json).unwrap(), hello);
        let warned = HelloAnswer {
            warnings: vec!["metadata_reachable".into(), "swap_enabled".into()],
            ..hello
        };
        let json = serde_json::to_value(&warned).unwrap();
        assert_eq!(
            json["warnings"],
            serde_json::json!(["metadata_reachable", "swap_enabled"])
        );
        assert_eq!(serde_json::from_value::<HelloAnswer>(json).unwrap(), warned);
    }

    #[test]
    fn the_store_call_has_the_specified_shape() {
        let call: StoreCall = serde_json::from_str(
            r#"{"storeId":"00000000-0000-0000-0000-000000000000","verb":"close"}"#,
        )
        .unwrap();
        assert_eq!(call.verb, StoreVerb::Close);
        assert!(
            serde_json::from_str::<StoreCall>(
                r#"{"storeId":"00000000-0000-0000-0000-000000000000","verb":"park"}"#
            )
            .is_err()
        );
        let answer = StoreCallAnswer {
            state: StoreCallState::Locked,
            committed: Some(crate::broker::api::NameParts {
                generation: 3,
                sequence: 4,
            }),
            reason: Some(LockReason::OutOfMemory),
        };
        assert_eq!(
            serde_json::to_value(&answer).unwrap(),
            serde_json::json!({
                "state": "locked",
                "committed": { "generation": 3, "sequence": 4 },
                "reason": "out_of_memory"
            })
        );
        assert_eq!(StoreVerb::Save.limit().as_secs(), 10);
        assert_eq!(StoreVerb::Compact.limit().as_secs(), 150);
    }

    #[test]
    fn protocols_and_counters() {
        assert_eq!(shared_protocol(&[1, 2]), Some(2));
        assert_eq!(shared_protocol(&[2]), Some(2));
        // A build that speaks only the first protocol sends a user, not a slot.
        assert_eq!(shared_protocol(&[1]), None);
        let max = Counters {
            requests: u64::MAX,
            ..Counters::default()
        };
        assert_eq!(max.saturating_add(max).requests, u64::MAX);
    }
}
