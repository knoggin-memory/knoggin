// SPDX-License-Identifier: AGPL-3.0-only
//! `StoreBackend`: where an open store gets its key and its snapshots. `LocalBackend`
//! (files and the local key provider) and the server's `RouterBackend` implement it.

use std::fmt;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use knoggin_core::StoreId;
use knoggin_core::snapshot::{ChainPolicy, SnapshotFile, SnapshotName};
use knoggin_core::time::Timestamp;
use knoggin_crypto::container::{Header, Sealer};
use knoggin_crypto::{DataKey, KeyError, KeyProvider, KeyScope, WrappedKey};
use uuid::Uuid;

use crate::error::LockReason;

/// Opens and saves stores. Used as `Arc<dyn StoreBackend>`.
#[async_trait]
pub trait StoreBackend: Send + Sync + fmt::Debug {
    /// The save policy when the backend supports change files.
    fn chain_policy(&self) -> Option<ChainPolicy> {
        None
    }

    /// Whether a forget can be saved in a change before its standalone copy.
    /// Local backends support it. Hosted workers use the rule of their open.
    fn deferred_forget(&self, _store: StoreId) -> bool {
        true
    }

    /// Held by the host across snapshot selection, authentication and any fallback,
    /// for backends that reconcile a pending record write before it can be flushed.
    async fn lock_open(&self, _store: StoreId) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        None
    }

    /// Reconcile a pending record write under the open lock. The result names the loaded
    /// tip (empty for a new store), or a corrupt file that limits subsequent fallback.
    fn open_result(
        &self,
        _store: StoreId,
        _result: Result<Option<SnapshotName>, SnapshotName>,
        _restore: Option<RestoreRef>,
    ) {
    }

    /// A new data key for this open's snapshots, the generation, the next sequence, the
    /// path to load and the keys that read it. With `after`, a file at that name could
    /// not be read. Pick a point below it, at or above the store's recorded newest.
    async fn open(
        &self,
        store: StoreId,
        after: Option<SnapshotName>,
    ) -> Result<OpenedStore, BackendError>;

    /// Confirms that a recovered point was authenticated before it is served.
    async fn confirm_open(
        &self,
        _store: StoreId,
        _tip: Option<SnapshotName>,
        _next_sequence: u64,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    /// Writes one sealed snapshot under its name; never overwrites one. Returns only once
    /// the snapshot is saved for good: on the server uploaded and recorded as the newest,
    /// locally linked under its name with the folder synced.
    async fn save(&self, store: StoreId, snapshot: SealedSnapshot) -> Result<(), BackendError>;

    /// Proves the selected standalone point and completes the named hosted request.
    async fn record_full_copy(
        &self,
        _store: StoreId,
        _request: Uuid,
        _name: SnapshotName,
    ) -> Result<(), BackendError> {
        Err(BackendError::Unavailable)
    }

    /// Reserves up to `bytes` more for `store` with whoever counts its account. Answers what
    /// was granted, which may be less or nothing. Called only for a store opened with a
    /// `quota_limit`.
    async fn reserve(&self, store: StoreId, bytes: u64) -> Result<Reserved, BackendError>;

    /// The snapshot that `restore` loads cannot be used, for `reason` (`snapshot_unreadable`,
    /// `out_of_memory`, `format_too_new` or `key_unavailable`): the restore ends as failed,
    /// so that the next `open` hands out the store's newest. An error leaves the store
    /// locked, as a backend that does not end restores this way does.
    async fn restore_failed(
        &self,
        _store: StoreId,
        _restore: RestoreRef,
        _reason: &'static str,
    ) -> Result<(), BackendError> {
        Err(BackendError::Unavailable)
    }
}

/// What a `reserve` granted, and the account's figures after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reserved {
    /// Bytes granted, at most the bytes asked for.
    pub granted: u64,
    /// The account's usage, reserved room included.
    pub used: u64,
    /// The account's limit.
    pub limit: u64,
}

/// The storage room one open store holds with its account, in bytes of the engine's
/// estimate. A client write is accepted only with room left, and a commit sets what the
/// store keeps reserved.
#[derive(Debug)]
pub struct Room {
    /// The account's limit; `None` when no cap applies.
    pub(crate) limit: Option<u64>,
    /// The store's estimate, as the host keeps it.
    pub(crate) estimated: Arc<AtomicU64>,
    /// One reserve or one commit at a time for this store.
    pub(crate) state: tokio::sync::Mutex<RoomState>,
}

/// What a store has reserved since its last committed snapshot.
#[derive(Debug, Default)]
pub(crate) struct RoomState {
    /// The estimate when the last committed snapshot was encoded; at open, after the load.
    pub(crate) base: u64,
    /// Reserved since `base`.
    pub(crate) granted: u64,
    /// The last answer of `reserve`, for the refusal's figures.
    pub(crate) last: Option<Reserved>,
}

impl RoomState {
    /// The room left at estimate `estimated`: what was granted less the growth since `base`.
    pub(crate) fn left(&self, estimated: u64) -> u64 {
        self.granted
            .saturating_sub(estimated.saturating_sub(self.base))
    }
}

/// The room figures one snapshot's commit carries.
#[derive(Debug)]
pub struct RoomCommit {
    pub(crate) room: Arc<Room>,
    /// The estimate when the snapshot was encoded.
    pub(crate) encoded: u64,
    /// The vectors of the embeddings that were pending when it was encoded: the estimate
    /// counts them, the snapshot does not hold them yet.
    pub(crate) pending_bytes: u64,
}

impl RoomCommit {
    /// Takes the store's room lock for the commit: no `reserve` of the store runs until the
    /// lock is dropped. Take it right before the commit call.
    pub async fn lock(&self) -> RoomLock<'_> {
        let state = self.room.state.lock().await;
        let now = self.room.estimated.load(Ordering::Relaxed);
        RoomLock {
            state,
            encoded: self.encoded,
            growth: now.saturating_sub(self.encoded),
            pending_bytes: self.pending_bytes,
        }
    }
}

/// The store's room lock, held across one commit.
#[derive(Debug)]
pub struct RoomLock<'a> {
    state: tokio::sync::MutexGuard<'a, RoomState>,
    encoded: u64,
    growth: u64,
    pending_bytes: u64,
}

impl RoomLock<'_> {
    /// What the commit keeps reserved: the growth since the encode, and the pending vectors.
    pub fn keep(&self) -> u64 {
        self.growth.saturating_add(self.pending_bytes)
    }

    /// The commit went through: room now counts from the committed snapshot, with the
    /// growth since its encode kept.
    pub fn committed(mut self) {
        self.state.base = self.encoded;
        self.state.granted = self.growth;
    }
}

/// A restore an open loaded: its ID, which only its own commit names, and its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreRef {
    /// The restore's ID.
    pub id: Uuid,
    /// The snapshot it loads.
    pub from: SnapshotName,
}

/// What `open` hands the host.
pub struct OpenedStore {
    /// The data key of this open, new at every open: it seals every snapshot this open
    /// writes.
    pub key: DataKey,
    /// Its wrapped form; every snapshot header carries it and its `kek_id`.
    pub wrapped: WrappedKey,
    /// The generation of this open: lease generation on the server, open counter locally.
    pub generation: u64,
    /// The first sequence to write.
    pub next_sequence: u64,
    /// The snapshot is a restore's target: no fall-back on a failed read, and every save
    /// carries the restore until one goes through.
    pub restore: Option<RestoreRef>,
    /// The store record's forget counter. The host raises the loaded store's counter to it
    /// (one more on a restore), so the counter never goes back.
    pub forget_epoch: u64,
    /// The limit of the store's account. `None`: no cap applies, the host never calls
    /// `reserve` and every commit keeps nothing reserved.
    pub quota_limit: Option<u64>,
    /// The path to load, full copy first, or empty for a new store.
    pub chain: Vec<SnapshotSource>,
    /// Write a fresh full copy after loading the path.
    pub rebase: bool,
}

impl fmt::Debug for OpenedStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenedStore")
            .field("generation", &self.generation)
            .field("next_sequence", &self.next_sequence)
            .field("restore", &self.restore)
            .field("forget_epoch", &self.forget_epoch)
            .field("quota_limit", &self.quota_limit)
            .field("chain", &self.chain)
            .field("rebase", &self.rebase)
            .finish_non_exhaustive()
    }
}

/// The key that reads snapshot `name` of `store`, from that snapshot's own header: `None`
/// when the header names another store, generation or sequence, or when its key does not
/// unwrap for this store and the name's generation. Other key errors are the caller's.
pub async fn header_key(
    keys: &dyn KeyProvider,
    store: StoreId,
    name: SnapshotName,
    header: &Header,
) -> Result<Option<DataKey>, KeyError> {
    if header.expect(store, name).is_err() {
        return Ok(None);
    }
    let scope = KeyScope {
        store,
        generation: name.generation(),
    };
    match keys.unwrap(scope, &header.wrapped_key()).await {
        Ok(key) => Ok(Some(key)),
        Err(KeyError::Unwrap) => Ok(None),
        Err(e) => Err(e),
    }
}

/// A snapshot to load: its name and a reader over its sealed bytes. The host reads it
/// inside a blocking task, so a reader that bridges an async download is built lazily.
pub struct SnapshotSource {
    /// Its name and the file it extends.
    pub file: SnapshotFile,
    /// The key for this file. `None` means the header gave no usable key.
    pub read_key: Option<DataKey>,
    /// The sealed file, header first.
    pub reader: Box<dyn Read + Send>,
}

impl fmt::Debug for SnapshotSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SnapshotSource")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

/// One snapshot to write: its name, its sealed bytes as chunks, and the figures that the
/// commit records.
pub struct SealedSnapshot {
    /// The name, which the header carries too.
    pub name: SnapshotName,
    /// The previous file for a change file.
    pub prev: Option<SnapshotName>,
    /// The header, then each sealed chunk. Sealing happens as the chunks are taken, so
    /// consume it on a blocking thread.
    pub chunks: Sealer,
    /// The whole file's length (`container::sealed_len`).
    pub len: u64,
    /// The sealed bytes needed to load this point, including its ancestors.
    pub path_bytes: u64,
    /// Memories in every phase.
    pub memory_count: u64,
    /// Namespaces.
    pub namespace_count: u64,
    /// The last client write.
    pub last_write_at: Option<Timestamp>,
    /// The client of the last client write. Sensitive.
    pub last_write_client: Option<String>,
    /// The restore the open loaded, until a save after it has gone through.
    pub restored: Option<RestoreRef>,
    /// The store's forget counter in this snapshot.
    pub forget_epoch: u64,
    /// With a cap: the room figures that the commit sends, under the store's room lock.
    pub room: Option<RoomCommit>,
}

impl fmt::Debug for SealedSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedSnapshot")
            .field("name", &self.name)
            .field("prev", &self.prev)
            .field("len", &self.len)
            .field("memory_count", &self.memory_count)
            .field("namespace_count", &self.namespace_count)
            .field("forget_epoch", &self.forget_epoch)
            .finish_non_exhaustive()
    }
}

/// Why a backend call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    /// That sequence exists. Take the next.
    #[error("the snapshot name is taken")]
    NameTaken,
    /// The backend requires a full copy for the next save.
    #[error("a full snapshot is required")]
    RebaseRequired,
    /// The lease is gone: stop serving at once and write nothing more.
    #[error("the lease was lost")]
    LeaseLost,
    /// The store is deleted: drop it without saving.
    #[error("the store is deleted")]
    Deleted,
    /// The hourly upload budget is used up: keep the changes, take no writes until an
    /// upload goes through.
    #[error("the upload budget is used up")]
    OverBudget,
    /// The upload would put the account past its hard storage line: keep the changes,
    /// take no client writes until a save goes through.
    #[error("the storage allowance is used up")]
    OverQuota,
    /// The store cannot be opened.
    #[error("the store is locked")]
    Locked(LockReason),
    /// Try again later.
    #[error("the backend is unavailable")]
    Unavailable,
    /// A bug: the backend's own work panicked. Answered as `internal`.
    #[error("the backend failed")]
    Internal,
}

impl BackendError {
    /// A short fixed word for logs and metrics.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NameTaken => "name_taken",
            Self::RebaseRequired => "rebase_required",
            Self::LeaseLost => "lease_lost",
            Self::Deleted => "deleted",
            Self::OverBudget => "over_budget",
            Self::OverQuota => "over_quota",
            Self::Locked(_) => "locked",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }
}
