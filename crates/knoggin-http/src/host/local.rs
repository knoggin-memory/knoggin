// SPDX-License-Identifier: AGPL-3.0-only
//! `LocalBackend`: snapshot files under `<data dir>/stores/<store id>/`, each sealed with
//! the data key of the open that wrote it, which its header carries wrapped by the local
//! key provider. Every open makes a new data key.
//!
//! A save that holds a new forget or starts an extendable chain writes the store record
//! at once. Other saves reach the record within a minute. Thinning runs
//! at open and from `thin_all`, with the server's rules (`thin`): marks,
//! the forget rules, so older files go 24 to 25 hours after a forget, and the windows.
//!
//! With a storage limit (`set_quota`), the store sizes and reservations live in memory
//! under one mutex: usage is every store of the user, the open ones by their figures here,
//! the others by their records. There is no hard line locally: every program running as
//! the user can write the data folder.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use knoggin_core::snapshot::{
    self, ChainPolicy, PER_FILE_BYTES, SnapshotFile, SnapshotName, SnapshotObject, ThinRules,
};
use knoggin_core::time::Timestamp;
use knoggin_core::{Sensitive, StoreId, UserId};
use knoggin_crypto::container::{self, ContainerError, Header};
use knoggin_crypto::{KeyError, KeyProvider, KeyScope};
use knoggin_state::record::{Account, Newest, NotCommitted, RestoreDrop, StoreRecord};
use knoggin_state::{Clock, StateError, Stores};

use super::backend::{
    BackendError, OpenedStore, Reserved, RestoreRef, SealedSnapshot, SnapshotSource, header_key,
};
use super::{LoadError, MAX_SNAPSHOT_TRIES, StoreHost, read_chain};
use crate::error::LockReason;

/// A temporary file nothing has written to for this long belongs to no save in progress:
/// a save writes its own from start to end.
const STRAY_TEMP_AGE: Duration = Duration::from_secs(10 * 60);

/// The local install's backend.
pub struct LocalBackend {
    stores_dir: PathBuf,
    keys: Arc<dyn KeyProvider>,
    records: Stores,
    retention_days: u32,
    clock: Clock,
    /// `limits.stored_bytes_per_user`; 0 is no limit.
    quota: AtomicU64,
    saves: Mutex<HashMap<StoreId, Tracked>>,
    /// A flush waits for an open to reconcile its pending save. A thinning pass reads
    /// the record under the same lock so it sees the restore's allocation before upload.
    record_flushes: Mutex<HashMap<StoreId, Weak<tokio::sync::Mutex<()>>>>,
}

impl std::fmt::Debug for LocalBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalBackend")
            .field("retention_days", &self.retention_days)
            .finish_non_exhaustive()
    }
}

/// Per store: its owner, the name and the forget counter its record holds, the last
/// save, which a flush writes into the record, and its size and reserved room.
#[derive(Clone)]
struct Tracked {
    user: UserId,
    recorded: Option<SnapshotName>,
    forget_epoch: u64,
    rebase_pending: bool,
    last: Option<LastSave>,
    /// The newest readable point on the normal line when this restore opened.
    before_restore: Option<SnapshotName>,
    /// The bytes needed to read the newest snapshot.
    snapshot_bytes: u64,
    /// Room reserved since.
    reserved: u64,
}

/// The figures of one save.
#[derive(Clone)]
struct LastSave {
    name: SnapshotName,
    memory_count: u64,
    namespace_count: u64,
    last_write_ms: Option<i64>,
    last_write_client: Option<String>,
    forget_epoch: u64,
    full: bool,
    /// The full path's size.
    len: u64,
}

impl LocalBackend {
    /// Snapshots under `data_dir/stores`, keys from `keys`, records through `records`.
    /// `retention_days` is the setting `retention.days`; `clock` times the forget rules.
    pub fn new(
        data_dir: &Path,
        keys: Arc<dyn KeyProvider>,
        records: Stores,
        retention_days: u32,
        clock: Clock,
    ) -> Self {
        Self {
            stores_dir: data_dir.join("stores"),
            keys,
            records,
            retention_days,
            clock,
            quota: AtomicU64::new(0),
            saves: Mutex::new(HashMap::new()),
            record_flushes: Mutex::new(HashMap::new()),
        }
    }

    /// Sets `limits.stored_bytes_per_user`: the most a user may store, over every store of
    /// theirs. `None` (the default) is no limit. Read at each open.
    pub fn set_quota(&self, limit: Option<u64>) {
        self.quota.store(limit.unwrap_or(0), Ordering::Relaxed);
    }

    fn quota(&self) -> Option<u64> {
        Some(self.quota.load(Ordering::Relaxed)).filter(|l| *l > 0)
    }

    /// The folder of one store's snapshot files.
    pub fn store_dir(&self, store: StoreId) -> PathBuf {
        self.stores_dir.join(store.to_string())
    }

    /// Writes the counts, the name and the forget counter of each store's last save into
    /// its record, for the stores where they changed. The daemon calls it once a minute
    /// and at shutdown; it also finishes a forget's record write that failed at its save.
    pub async fn flush_records(&self) -> Result<(), StateError> {
        let stores: Vec<_> = self
            .saves()
            .iter()
            .filter(|(_, tracked)| tracked.last.is_some())
            .map(|(&id, _)| id)
            .collect();
        for id in stores {
            self.flush_store(id).await?;
        }
        Ok(())
    }

    /// `flush_records` for one store: its last save reaches its record now, so the record
    /// names the store's newest snapshot.
    pub async fn flush_store(&self, store: StoreId) -> Result<(), StateError> {
        let _flush = self.lock_record_flush(store).await;
        let dirty = self.saves().get(&store).and_then(|t| {
            let last = t.last.clone()?;
            (t.recorded != Some(last.name) || last.forget_epoch > t.forget_epoch)
                .then_some((t.user, last))
        });
        match dirty {
            Some((user, save)) => self.write_record(store, user, &save).await,
            None => Ok(()),
        }
    }

    /// One store's snapshot files, highest name first.
    pub async fn files(&self, store: StoreId) -> io::Result<Vec<SnapshotObject>> {
        let dir = self.store_dir(store);
        tokio::task::spawn_blocking(move || list(&dir))
            .await
            .map_err(io::Error::other)?
    }

    /// One save into the record: `note_forget` and `newest` in one update, then the marks
    /// that protect nothing any more are dropped, as every commit does. `newest` only
    /// rises, so a flush that races a later save never lowers it.
    async fn write_record(
        &self,
        id: StoreId,
        user: UserId,
        save: &LastSave,
    ) -> Result<(), StateError> {
        let now = (self.clock)();
        let name = Newest::from(save.name);
        let (_, updated) = self
            .records
            .clone()
            .with_owner_allowance(self.quota().is_some())
            .update(user, id, |r| {
                r.note_forget(name, save.forget_epoch, now, save.full);
                if r.newest.is_none_or(|n| n < name) {
                    r.newest = Some(name);
                    r.snapshot_bytes = save.len;
                    r.memory_count = save.memory_count;
                    r.namespace_count = save.namespace_count;
                    r.last_write_ms = save.last_write_ms;
                    r.last_write_client = save.last_write_client.clone().map(Sensitive::new);
                }
                r.drop_spent_marks(now);
                Ok::<(), StateError>(())
            })
            .await?;
        if let Some(t) = self.saves().get_mut(&id) {
            t.recorded = t.recorded.max(Some(save.name));
            t.forget_epoch = t.forget_epoch.max(save.forget_epoch);
            if t.recorded == Some(save.name) {
                t.rebase_pending = updated.value.rebase.is_some();
            }
        }
        Ok(())
    }

    /// A restore's save, its commit: written into the record at once with the restore's
    /// steps (`StoreRecord::finish_restore`), so a later save that is lost before a flush
    /// never sends the next open back to the restore's target. Refused as `Deleted` (the
    /// host drops the store, and the next open reads the record again) when the record no
    /// longer waits for that restore or the restore ends without this save, as the broker
    /// refuses such a commit.
    async fn commit_restore(
        &self,
        store: StoreId,
        save: &LastSave,
        restored: RestoreRef,
    ) -> Result<(), BackendError> {
        let now = (self.clock)();
        let name = Newest::from(save.name);
        let (user, before) = self
            .saves()
            .get(&store)
            .map(|t| {
                (
                    t.user,
                    t.before_restore
                        .filter(|b| *b < save.name)
                        .map(Newest::from),
                )
            })
            .ok_or(BackendError::Unavailable)?;
        let retention_days = self.retention_days;
        let written = self
            .records
            .clone()
            .with_owner_allowance(self.quota().is_some())
            .update(user, store, |r| {
                let outcome = match r.restore_commit_check(restored.id, restored.from.into(), now) {
                    Err(NotCommitted::Changed) => return Err(LocalCommit::Changed),
                    Err(NotCommitted::Dropped(why)) => {
                        r.drop_restore(why, Some(now));
                        Err(LocalCommit::Dropped(why))
                    }
                    Ok(()) => {
                        r.newest = r.newest.max(Some(name));
                        r.snapshot_bytes = save.len;
                        r.memory_count = save.memory_count;
                        r.namespace_count = save.namespace_count;
                        r.last_write_ms = save.last_write_ms;
                        r.last_write_client = save.last_write_client.clone().map(Sensitive::new);
                        r.finish_restore(
                            restored.id,
                            name,
                            before,
                            save.forget_epoch,
                            now,
                            retention_days,
                        )
                        .map_err(|_| LocalCommit::Changed)?;
                        Ok(())
                    }
                };
                r.drop_spent_marks(now);
                // A dropped restore is written, then refused.
                Ok(outcome)
            })
            .await;
        match written {
            Ok((Ok(()), ref updated)) => {
                crate::edge::snapshots::counted_restore("done");
                if let Some(t) = self.saves().get_mut(&store) {
                    t.rebase_pending = updated.value.rebase.is_some();
                }
            }
            Ok((Err(LocalCommit::Dropped(why)), _)) => {
                crate::edge::snapshots::counted_drop(why);
                tracing::warn!(
                    store_id = %store,
                    kind = "restore_dropped",
                    reason = why.as_str(),
                    "a restore was dropped at its save; the store opens from its newest"
                );
                return Err(BackendError::Deleted);
            }
            Ok((Err(_), _)) | Err(LocalCommit::Changed | LocalCommit::Dropped(_)) => {
                return Err(BackendError::Deleted);
            }
            Err(LocalCommit::State(e)) => return Err(state_error(&e)),
        }
        if let Some(t) = self.saves().get_mut(&store) {
            t.recorded = t.recorded.max(Some(save.name));
            t.forget_epoch = t.forget_epoch.max(save.forget_epoch);
        }
        Ok(())
    }

    fn saves(&self) -> std::sync::MutexGuard<'_, HashMap<StoreId, Tracked>> {
        self.saves.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn lock_record_flush(&self, store: StoreId) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self
                .record_flushes
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(lock) = locks.get(&store).and_then(Weak::upgrade) {
                lock
            } else {
                locks.retain(|_, lock| lock.strong_count() != 0);
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(store, Arc::downgrade(&lock));
                lock
            }
        };
        lock.lock_owned().await
    }

    /// Notes an open, which counts the store at the size of the file it loads with nothing
    /// reserved.
    fn remember_open(&self, record: &StoreRecord, size: u64, before_restore: Option<SnapshotName>) {
        let recorded = record.newest.and_then(Newest::name);
        let mut saves = self.saves();
        let t = saves.entry(record.id).or_insert(Tracked {
            user: record.user_id,
            recorded,
            forget_epoch: record.forget_epoch,
            rebase_pending: record.rebase.is_some(),
            last: None,
            before_restore: None,
            snapshot_bytes: 0,
            reserved: 0,
        });
        t.user = record.user_id;
        t.recorded = t.recorded.max(recorded);
        t.forget_epoch = t.forget_epoch.max(record.forget_epoch);
        t.rebase_pending = record.rebase.is_some();
        t.before_restore = before_restore;
        (t.snapshot_bytes, t.reserved) = (size, 0);
    }

    /// Read the path's headers to get each file's own key and its on-disk size.
    async fn read_sources(
        &self,
        store: StoreId,
        dir: &Path,
        path: Vec<SnapshotFile>,
    ) -> Result<(Vec<SnapshotSource>, u64, Option<String>), BackendError> {
        let dir = dir.to_owned();
        let (dir, headers) = tokio::task::spawn_blocking(move || {
            let headers = path
                .into_iter()
                .map(|file| Ok((file, read_header(&dir, file)?)))
                .collect::<Result<Vec<_>, BackendError>>()?;
            Ok::<_, BackendError>((dir, headers))
        })
        .await
        .map_err(|e| joined(&e))??;
        let base_kek = headers
            .first()
            .and_then(|(_, (header, _))| header.as_ref())
            .map(|h| h.kek_id.clone());
        let mut size = 0u64;
        let mut sources = Vec::with_capacity(headers.len());
        for (file, (header, len)) in headers {
            size = size.saturating_add(len);
            let mut read_key = None;
            if let Some(header) = header {
                read_key = header_key(&*self.keys, store, file.name, &header)
                    .await
                    .map_err(key_failed)?;
                if read_key.is_none() {
                    tracing::warn!(
                        store_id = %store,
                        snapshot = %file.name,
                        kind = "header_key",
                        "a snapshot's header gives no key"
                    );
                }
            }
            sources.push(SnapshotSource {
                file,
                read_key,
                reader: Box::new(LazyFile::Pending(dir.join(file.file_name()))),
            });
        }
        Ok((sources, size, base_kek))
    }

    /// A cold restore can be the first open after a save reached disk. Check the normal
    /// line with the same decoder and corruption fallback as a normal open. A previous
    /// attempt at this restore may also have uploaded a file, which belongs to its target.
    async fn readable_before_restore(
        &self,
        record: &StoreRecord,
        dir: &Path,
        files: &[SnapshotFile],
        floor: Option<SnapshotName>,
    ) -> Result<Option<SnapshotName>, BackendError> {
        let store = record.id;
        let recorded = record.newest.and_then(Newest::name);
        let skip =
            |name: SnapshotName| record.abandoned(name.into()) || restore_upload(record, name);
        let mut after = None;
        for _ in 0..MAX_SNAPSHOT_TRIES {
            let Ok(path) = pick(files, recorded, floor, after, None, &skip) else {
                break;
            };
            let Some(tip) = path.last().map(|f| f.name) else {
                break;
            };
            if floor.is_some_and(|floor| path[0].name < floor) {
                break;
            }
            let (sources, size, _) = match self.read_sources(store, dir, path).await {
                Ok(sources) => sources,
                Err(BackendError::Locked(LockReason::MasterKeyMissing)) => break,
                Err(error) => return Err(error),
            };
            let verified = tokio::task::spawn_blocking(move || {
                let mut sources = sources.into_iter();
                let base = sources.next().ok_or(LoadError::Corrupt(tip))?;
                read_chain(store, base, sources, size, None).map(|_| ())
            })
            .await
            .map_err(|e| joined(&e))?;
            match verified {
                Ok(()) => return Ok(Some(tip)),
                Err(LoadError::Corrupt(name)) => after = Some(name),
                Err(LoadError::Transit) => return Err(BackendError::Unavailable),
                Err(LoadError::FormatTooNew | LoadError::TooLarge) => break,
            }
        }
        Ok(None)
    }

    /// Thins one store's files by its record at `now_ms`. Thinning is tidying: a failure is
    /// logged and the next pass tries again.
    async fn thin_store(&self, record: &StoreRecord, now_ms: i64) {
        let dir = self.store_dir(record.id);
        let held = self
            .saves()
            .get(&record.id)
            .and_then(|t| t.last.as_ref().map(|s| s.name));
        let record = record.clone();
        let retention_days = self.retention_days;
        let thinned = tokio::task::spawn_blocking(move || {
            let mut objects = list(&dir)?;
            let pending = record.not_due_firsts(now_ms);
            let mut marks = record.thin_marks(now_ms);
            let newest = record.newest.and_then(Newest::name);
            let floor = record.floor_at(now_ms).and_then(Newest::name);
            // A restore's uploads wait for commit or abandonment. They cannot win the
            // normal line's retention windows while the restore is unfinished.
            objects.retain(|o| !restore_upload(&record, o.name));
            if record.restore.is_some_and(|r| r.opened_after.is_some())
                || record
                    .restore_to_load(|_| true, now_ms, retention_days)
                    .is_ok_and(|restore| restore.is_some())
            {
                let files: Vec<_> = objects
                    .iter()
                    .map(|o| SnapshotFile {
                        name: o.name,
                        prev: o.prev,
                    })
                    .collect();
                // The listing cannot tell which candidate authenticates. Keep the
                // normal line's possible Undo points and their paths until commit.
                // The usual rules for due deletes and the forget floor still apply.
                marks.extend(
                    normal_paths(&files, newest, floor, None, &|n| record.abandoned(n.into()))
                        .filter_map(|path| path.last().map(|f| f.name))
                        .filter(|&name| newest != Some(name))
                        .map(|name| snapshot::Mark {
                            name,
                            kind: snapshot::MarkKind::Manual,
                            kept: false,
                            keep_until_ms: Some(i64::MAX),
                            delete_due_ms: None,
                        }),
                );
            }
            let names: Vec<_> = objects.iter().map(|o| o.name).collect();
            let abandoned = record.abandoned_names(&names, now_ms);
            let rules = ThinRules {
                newest,
                restore: record.restore.and_then(|r| r.target.name()),
                floor,
                pending: &pending,
                marks: &marks,
                abandoned: &abandoned,
                retention_days,
            };
            thin(&dir, &objects, &rules, now_ms, held.as_slice())
        })
        .await;
        match thinned {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!(kind = ?e.kind(), "removing old snapshot files failed"),
            Err(e) => {
                joined(&e);
            }
        }
    }

    async fn thin_current(&self, store: StoreId, now_ms: i64) {
        let _open = self.lock_record_flush(store).await;
        match self.records.get(store).await {
            Ok(Some(r)) if r.value.deleted_at_ms.is_none() => {
                self.thin_store(&r.value, now_ms).await;
            }
            // No record, or marked deleted: erasing takes care of those files.
            Ok(_) => {}
            Err(e) => {
                state_error(&e);
            }
        }
    }

    /// Thins every store folder that has a record whose store is not marked deleted, by
    /// the record's rules at `now_ms`. The daemon runs it at start and every minute, so a
    /// purge that fell due while the daemon was stopped happens at its next run.
    pub async fn thin_all(&self, now_ms: i64) {
        self.maintain_stores(now_ms, None).await;
    }

    /// The daemon's minute pass. Closed stores waiting for a full copy are opened and
    /// write it before their ordinary idle close.
    pub async fn maintain(&self, now_ms: i64, host: &StoreHost) {
        self.maintain_stores(now_ms, Some(host)).await;
    }

    async fn maintain_stores(&self, now_ms: i64, host: Option<&StoreHost>) {
        let dir = self.stores_dir.clone();
        let listed = tokio::task::spawn_blocking(move || -> io::Result<Vec<StoreId>> {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(e),
            };
            let mut ids = Vec::new();
            for entry in entries {
                let text = entry?.file_name();
                if let Some(id) = text.to_str().and_then(|t| uuid::Uuid::parse_str(t).ok()) {
                    ids.push(StoreId::from_uuid(id));
                }
            }
            Ok(ids)
        })
        .await;
        let ids = match listed {
            Ok(Ok(ids)) => ids,
            Ok(Err(e)) => {
                tracing::warn!(kind = ?e.kind(), "the stores folder could not be listed");
                return;
            }
            Err(e) => {
                joined(&e);
                return;
            }
        };
        for id in ids {
            self.thin_current(id, now_ms).await;
            if let Some(host) = host
                && !host.is_open(id)
                && self.records.get(id).await.is_ok_and(|r| {
                    r.is_some_and(|r| r.value.deleted_at_ms.is_none() && r.value.rebase.is_some())
                })
                && let Err(e) = host.compact(id).await
            {
                tracing::warn!(store_id = %id, code = e.code.as_str(), "the store's full copy could not be written");
            }
        }
    }
}

/// The usage of a user's account: each of their stores that is not shared, by its
/// figures here when this process has opened it, else by its record. Deleted stores
/// count until they are erased.
fn used(saves: &HashMap<StoreId, Tracked>, user: UserId, records: &[StoreRecord]) -> u64 {
    records
        .iter()
        .filter(|r| r.account() == Account::Owner(user))
        .map(|r| match saves.get(&r.id) {
            Some(t) => t
                .snapshot_bytes
                .saturating_add(t.reserved)
                .saturating_add(r.kept_bytes),
            None => r.used_bytes(),
        })
        .fold(0, u64::saturating_add)
}

/// Why a local restore's save does not commit it.
enum LocalCommit {
    /// The record no longer waits for that restore.
    Changed,
    /// The restore ended without it.
    Dropped(RestoreDrop),
    State(StateError),
}

impl From<StateError> for LocalCommit {
    fn from(e: StateError) -> Self {
        Self::State(e)
    }
}

fn state_error(e: &StateError) -> BackendError {
    tracing::warn!(kind = %state_kind(e), "the state database failed");
    BackendError::Unavailable
}

fn state_kind(e: &StateError) -> &'static str {
    match e {
        StateError::Conflict => "conflict",
        StateError::Unavailable(_) => "unavailable",
        _ => "other",
    }
}

#[async_trait]
impl super::backend::StoreBackend for LocalBackend {
    fn chain_policy(&self) -> Option<ChainPolicy> {
        Some(ChainPolicy::LOCAL)
    }

    async fn lock_open(&self, store: StoreId) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        Some(self.lock_record_flush(store).await)
    }

    fn open_result(
        &self,
        store: StoreId,
        result: Result<Option<SnapshotName>, SnapshotName>,
        restore: Option<RestoreRef>,
    ) {
        let mut saves = self.saves();
        let Some(t) = saves.get_mut(&store) else {
            return;
        };
        let discard = match result {
            Ok(tip) => {
                let selected = if restore.is_some() {
                    t.before_restore
                } else {
                    tip
                };
                t.last
                    .as_ref()
                    .is_some_and(|last| Some(last.name) != selected)
            }
            Err(name) => restore.is_none() && t.last.as_ref().is_some_and(|last| last.name >= name),
        };
        if discard {
            t.last = None;
        }
    }

    async fn open(
        &self,
        store: StoreId,
        after: Option<SnapshotName>,
    ) -> Result<OpenedStore, BackendError> {
        let record = self
            .records
            .get(store)
            .await
            .map_err(|e| state_error(&e))?
            .ok_or(BackendError::Deleted)?
            .value;
        if record.deleted_at_ms.is_some() {
            return Err(BackendError::Deleted);
        }
        let now = (self.clock)();
        let recorded = record.newest.and_then(Newest::name);
        let floor = record.floor_at(now).and_then(Newest::name);
        if after.is_none() {
            self.thin_store(&record, now).await;
        }
        let dir = self.store_dir(store);
        let files = {
            let dir = dir.clone();
            tokio::task::spawn_blocking(move || snapshot_files(&dir))
                .await
                .map_err(|e| joined(&e))?
                .map_err(read_error)?
        };
        // Check the entire path, since a change file alone cannot be restored.
        let listed = |n: Newest| {
            n.name()
                .and_then(|n| snapshot::path(&files, n))
                .is_some_and(|path| floor.is_none_or(|f| path[0].name >= f))
        };
        let mut next = record.clone();
        let restore = match record.restore_to_load(listed, now, self.retention_days) {
            Ok(restore) => restore,
            Err(why) => {
                tracing::warn!(
                    store_id = %store,
                    kind = "restore_dropped",
                    reason = why.as_str(),
                    "a waiting restore was dropped; the store opens from its newest"
                );
                crate::edge::snapshots::counted_drop(why);
                next.drop_restore(why, Some(now));
                None
            }
        };
        // A restore's target is loaded as it is: no fall-back to another file.
        if restore.is_some() && after.is_some() {
            return Err(BackendError::Locked(LockReason::SnapshotUnreadable));
        }
        let generation = next_generation(&files, &next)?;
        let path = pick(
            &files,
            recorded,
            floor,
            after,
            restore.map(|(_, from)| from),
            &|n| next.abandoned(n.into()),
        )?;
        let before_restore = if restore.is_some() {
            self.readable_before_restore(&next, &dir, &files, floor)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        store_id = %store,
                        kind = error.kind(),
                        "the snapshot from before the restore could not be read"
                    );
                    None
                })
        } else {
            None
        };
        // What this open writes starts at its own generation: abandoned ranges end there,
        // and a restore it loads notes where its saves begin.
        next.note_open(
            Newest {
                generation,
                sequence: 1,
            },
            restore.is_some(),
        );
        if next != record {
            let user = record.user_id;
            self.records
                .update(user, store, |r| {
                    if *r != record {
                        return Err(StateError::Conflict);
                    }
                    *r = next.clone();
                    Ok(())
                })
                .await
                .map_err(|e| state_error(&e))?;
        }
        // A new data key for what this open writes.
        let scope = KeyScope { store, generation };
        let (key, wrapped) = self.keys.generate(scope).await.map_err(key_failed)?;
        let (chain, size, base_kek) = match self.read_sources(store, &dir, path).await {
            Err(BackendError::Locked(LockReason::MasterKeyMissing))
                if let Some((id, from)) = restore =>
            {
                self.restore_failed(store, RestoreRef { id, from }, "key_unavailable")
                    .await?;
                return self.open(store, None).await;
            }
            result => result?,
        };
        // Older full copies can stand on their own even before their record is flushed.
        // Anchor one recovered ahead of its record before writing changes based on it.
        let rebase = record.rebase.is_some()
            || chain.first().is_some_and(|base| {
                base_kek.is_some_and(|kek| kek != wrapped.kek_id)
                    || floor.is_some_and(|floor| base.file.name < floor)
                    || (chain.len() == 1
                        && can_anchor(size)
                        && recorded.is_some_and(|n| n < base.file.name))
            });
        self.remember_open(&next, size, before_restore);
        Ok(OpenedStore {
            key,
            wrapped,
            generation,
            next_sequence: 1,
            restore: restore.map(|(id, from)| RestoreRef { id, from }),
            forget_epoch: record.forget_epoch,
            quota_limit: self.quota(),
            chain,
            rebase,
        })
    }

    async fn save(&self, store: StoreId, snapshot: SealedSnapshot) -> Result<(), BackendError> {
        let dir = self.store_dir(store);
        let SealedSnapshot {
            name,
            prev,
            chunks,
            len: _,
            path_bytes: len,
            memory_count,
            namespace_count,
            last_write_at,
            last_write_client,
            forget_epoch,
            room,
            restored,
        } = snapshot;
        let file = SnapshotFile { name, prev };
        tokio::task::spawn_blocking(move || write_file(&dir, file, chunks))
            .await
            .map_err(|e| joined(&e))??;
        let save = LastSave {
            name,
            memory_count,
            namespace_count,
            last_write_ms: last_write_at.map(|t| t.millis()),
            last_write_client,
            forget_epoch,
            full: prev.is_none(),
            len,
        };
        // The commit: the store counts at the file's size, keeping reserved at most the
        // room it held beyond it.
        let lock = match &room {
            Some(room) => Some(room.lock().await),
            None => None,
        };
        let keep = lock.as_ref().map_or(0, |l| l.keep());
        // A restore's save is its commit: the record is written now, or the save fails.
        if let Some(restored) = restored {
            self.commit_restore(store, &save, restored).await?;
        }
        let record_write = self.saves().get_mut(&store).map(|t| {
            // A save whose reply was lost may already be in the record. The retry's
            // change is its sibling, so record the retry before acknowledging it.
            let replaces = prev.is_some_and(|p| {
                t.recorded.is_some_and(|r| r > p) || t.last.as_ref().is_some_and(|l| l.name > p)
            });
            t.last = Some(save.clone());
            let counted = t.snapshot_bytes.saturating_add(t.reserved);
            (t.snapshot_bytes, t.reserved) = (len, keep.min(counted.saturating_sub(len)));
            (
                t.user,
                replaces || forget_epoch > t.forget_epoch || (save.full && t.rebase_pending),
            )
        });
        if let Some(lock) = lock {
            lock.committed();
        }
        // The record must name a forget, a new chain's base or a retried change that
        // replaced a sibling before the host can recover any later changes.
        if let Some((user, write_now)) = record_write {
            let anchor = restored.is_none() && prev.is_none() && can_anchor(len);
            if (write_now || anchor)
                && let Err(e) = self.write_record(store, user, &save).await
            {
                return Err(state_error(&e));
            }
        }
        Ok(())
    }

    async fn restore_failed(
        &self,
        store: StoreId,
        restore: RestoreRef,
        reason: &'static str,
    ) -> Result<(), BackendError> {
        let record = self
            .records
            .get(store)
            .await
            .map_err(|e| state_error(&e))?
            .ok_or(BackendError::Deleted)?
            .value;
        let now = (self.clock)();
        self.records
            .update(record.user_id, store, |r| {
                if r.last_restore
                    .as_ref()
                    .is_some_and(|l| l.id == restore.id && l.state.unfinished())
                {
                    r.fail_restore(reason, Some(now));
                }
                Ok::<_, StateError>(())
            })
            .await
            .map_err(|e| state_error(&e))?;
        crate::edge::snapshots::counted_restore("failed");
        tracing::warn!(
            store_id = %store,
            kind = "restore_failed",
            reason,
            "a restore's snapshot could not be used; the store opens from its newest"
        );
        Ok(())
    }

    async fn reserve(&self, store: StoreId, bytes: u64) -> Result<Reserved, BackendError> {
        let Some(limit) = self.quota() else {
            return Ok(Reserved {
                granted: bytes,
                used: 0,
                limit: 0,
            });
        };
        let user = self
            .saves()
            .get(&store)
            .map(|t| t.user)
            .ok_or(BackendError::Unavailable)?;
        let records: Vec<StoreRecord> = self
            .records
            .list(user)
            .await
            .map_err(|e| state_error(&e))?
            .into_iter()
            .map(|r| r.value)
            .collect();
        // One process and one mutex: the figures cannot change between the add and the
        // check.
        let mut saves = self.saves();
        let t = saves.get_mut(&store).ok_or(BackendError::Unavailable)?;
        t.reserved = t.reserved.saturating_add(bytes);
        let used = used(&saves, user, &records);
        let back = used.saturating_sub(limit).min(bytes);
        if let Some(t) = saves.get_mut(&store) {
            t.reserved = t.reserved.saturating_sub(back);
        }
        Ok(Reserved {
            granted: bytes - back,
            used: used - back,
            limit,
        })
    }
}

/// A blocking task that did not finish: a panic is a bug (`internal`), anything else is
/// a cancel at shutdown (`unavailable`). The error itself is never printed.
fn joined(e: &tokio::task::JoinError) -> BackendError {
    if e.is_panic() {
        tracing::error!(kind = "panic", "a snapshot file task panicked");
        BackendError::Internal
    } else {
        BackendError::Unavailable
    }
}

fn make_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// The store's files, highest name first, after removing stray temporary files.
fn snapshot_files(dir: &Path) -> io::Result<Vec<SnapshotFile>> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(text) = file_name.to_str() else {
            continue;
        };
        if text.ends_with(".kgs.tmp") || text.ends_with(".kgc.tmp") {
            remove_stray(&entry)?;
        } else if let Ok(file) = SnapshotFile::from_file_name(text) {
            out.push(file);
        }
    }
    out.sort_unstable_by_key(|f| std::cmp::Reverse(f.name));
    Ok(out)
}

/// Removes a temporary snapshot file that no save is writing any more: one untouched for
/// [`STRAY_TEMP_AGE`]. The daemon's minute pass can run while a store saves, and must not
/// take that save's file from under it.
// ponytail: a save that pauses longer (a laptop asleep in the middle of one) loses its file
// and is tried again; track the names being written if that is ever seen
fn remove_stray(entry: &fs::DirEntry) -> io::Result<()> {
    let modified = match entry.metadata().and_then(|m| m.modified()) {
        Ok(t) => t,
        // Its save finished between the listing and now.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    // A time ahead of the clock counts as fresh.
    if modified.elapsed().is_ok_and(|age| age >= STRAY_TEMP_AGE) {
        match fs::remove_file(entry.path()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

fn read_error(e: io::Error) -> BackendError {
    tracing::warn!(kind = ?e.kind(), "reading the store folder failed");
    BackendError::Unavailable
}

fn key_failed(e: KeyError) -> BackendError {
    match e {
        KeyError::UnknownMasterKey { .. } => BackendError::Locked(LockReason::MasterKeyMissing),
        _ => BackendError::Unavailable,
    }
}

fn can_anchor(len: u64) -> bool {
    len >= 2 * PER_FILE_BYTES
}

fn restore_upload(record: &StoreRecord, name: SnapshotName) -> bool {
    record
        .restore
        .and_then(|r| r.opened_after)
        .is_some_and(|after| Newest::from(name) > after)
}

/// A range remains unavailable for writes after thinning removes its files. Include its
/// boundaries and unfinished restore allocations when picking a fresh generation.
fn next_generation(files: &[SnapshotFile], record: &StoreRecord) -> Result<u64, BackendError> {
    let highest = record
        .abandoned
        .iter()
        .flat_map(|range| [Some(range.from), range.to])
        .chain([record.newest, record.restore.and_then(|r| r.opened_after)])
        .flatten()
        .map(|name| name.generation)
        .chain(files.first().map(|file| file.name.generation()))
        .max();
    let generation = highest.map_or(1, |g| g.saturating_add(1));
    SnapshotName::new(generation, 1).map_err(|_| BackendError::Unavailable)?;
    Ok(generation)
}

/// A restore names its own path. Otherwise start at the recorded newest, follow valid
/// extensions, and honor the forget floor. A standalone full copy can also be the latest
/// local save, because it can reach disk before the record does.
fn pick(
    files: &[SnapshotFile],
    recorded: Option<SnapshotName>,
    floor: Option<SnapshotName>,
    after: Option<SnapshotName>,
    target: Option<SnapshotName>,
    skip: &dyn Fn(SnapshotName) -> bool,
) -> Result<Vec<SnapshotFile>, BackendError> {
    let chosen = if let Some(target) = target {
        snapshot::path(files, target).filter(|path| floor.is_none_or(|f| path[0].name >= f))
    } else {
        normal_paths(files, recorded, floor, after, skip).next()
    };
    match chosen {
        Some(path) => Ok(path),
        None if after.is_none()
            && recorded.is_none()
            && floor.is_none()
            && target.is_none()
            && files.iter().all(|file| skip(file.name)) =>
        {
            Ok(Vec::new())
        }
        None => Err(BackendError::Locked(LockReason::SnapshotUnreadable)),
    }
}

fn normal_paths<'a>(
    files: &'a [SnapshotFile],
    recorded: Option<SnapshotName>,
    floor: Option<SnapshotName>,
    after: Option<SnapshotName>,
    skip: &'a dyn Fn(SnapshotName) -> bool,
) -> impl Iterator<Item = Vec<SnapshotFile>> + 'a {
    files
        .iter()
        .filter(move |file| {
            recorded.is_none_or(|n| file.name >= n)
                && floor.is_none_or(|f| file.name >= f)
                && after.is_none_or(|a| file.name < a)
                && !skip(file.name)
        })
        .filter_map(move |file| {
            let path = snapshot::path(files, file.name)?;
            let legal_path = path.iter().all(|part| !skip(part.name))
                && (recorded == Some(file.name) || floor.is_none_or(|f| path[0].name >= f));
            let continues = file.prev.is_none()
                || recorded.is_none_or(|n| path.iter().any(|part| part.name == n));
            (legal_path && continues).then_some(path)
        })
}

fn read_header(dir: &Path, file: SnapshotFile) -> Result<(Option<Header>, u64), BackendError> {
    let mut reader = File::open(dir.join(file.file_name())).map_err(read_error)?;
    let size = reader.metadata().map_err(read_error)?.len();
    let header = match container::read_header_from(&mut reader) {
        Ok(header) => Some(header),
        Err(ContainerError::Io(e)) => return Err(read_error(e)),
        Err(_) => None,
    };
    Ok((header, size))
}

/// Open a file when the decoder reaches it, so a long path holds only one descriptor.
enum LazyFile {
    Pending(PathBuf),
    Open(BufReader<File>),
}

impl Read for LazyFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Self::Pending(path) = self {
            *self = Self::Open(BufReader::new(File::open(path)?));
        }
        match self {
            Self::Open(file) => file.read(buf),
            Self::Pending(_) => unreachable!(),
        }
    }
}

/// The write steps: a temporary file, `sync_all`, a hard link that fails if the name
/// exists, removing the temporary file, syncing the folder.
fn write_file(
    dir: &Path,
    snapshot: SnapshotFile,
    chunks: impl Iterator<Item = Result<Vec<u8>, knoggin_crypto::container::ContainerError>>,
) -> Result<(), BackendError> {
    let failed = |e: io::Error| {
        tracing::warn!(kind = ?e.kind(), "writing a snapshot file failed");
        BackendError::Unavailable
    };
    make_dir(dir).map_err(failed)?;
    // Both kinds reserve the same name before checking the listing and publishing.
    let tmp = dir.join(snapshot.name.temp_file_name());
    let path = dir.join(snapshot.file_name());
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(BackendError::NameTaken),
        Err(e) => return Err(failed(e)),
    };
    let result = (|| {
        if snapshot_files(dir)
            .map_err(failed)?
            .iter()
            .any(|f| f.name == snapshot.name)
        {
            return Err(BackendError::NameTaken);
        }
        for chunk in chunks {
            let chunk = chunk.map_err(|_| {
                tracing::error!(kind = "seal", "sealing a snapshot failed");
                BackendError::Unavailable
            })?;
            file.write_all(&chunk).map_err(failed)?;
        }
        file.sync_all().map_err(failed)?;
        match fs::hard_link(&tmp, &path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(BackendError::NameTaken),
            Err(e) => Err(failed(e)),
        }
    })();
    let _ = fs::remove_file(&tmp);
    result?;
    File::open(dir).and_then(|d| d.sync_all()).map_err(failed)
}

/// The store's snapshot files, highest name first, dated by modification time. Stray `.tmp` files are removed first; a file another
/// pass removed meanwhile is left out.
pub(crate) fn list(dir: &Path) -> io::Result<Vec<SnapshotObject>> {
    let mut out = Vec::new();
    for file in snapshot_files(dir)? {
        let meta = match fs::metadata(dir.join(file.file_name())) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let modified = meta
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        out.push(SnapshotObject {
            name: file.name,
            prev: file.prev,
            last_modified: Timestamp::from_millis(modified),
            size_bytes: meta.len(),
        });
    }
    Ok(out)
}

/// Local retention: the server's `thin`, over the store's files. Removed files go highest
/// name first; a file another pass removed first is skipped. Returns what was removed, in
/// that order.
fn thin(
    dir: &Path,
    all: &[SnapshotObject],
    rules: &ThinRules<'_>,
    now_ms: i64,
    protected: &[SnapshotName],
) -> io::Result<Vec<SnapshotName>> {
    let labels = snapshot::thin_protecting(all, rules, Timestamp::from_millis(now_ms), protected);
    let mut removed = Vec::new();
    for (o, label) in all.iter().zip(labels) {
        if label.is_some() {
            continue;
        }
        let file = SnapshotFile {
            name: o.name,
            prev: o.prev,
        };
        match fs::remove_file(dir.join(file.file_name())) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => removed.push(o.name),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use knoggin_core::time::MILLIS_PER_DAY;

    use super::*;
    use crate::host::backend::StoreBackend;
    use crate::testing::{TestHost, fake_config};

    const MIB: u64 = 1 << 20;

    async fn local(quota: Option<u64>) -> (tempfile::TempDir, TestHost) {
        let dir = tempfile::tempdir().unwrap();
        let t = TestHost::new(dir.path(), fake_config(), true, Default::default()).await;
        t.backend.set_quota(quota);
        (dir, t)
    }

    /// Sets a store record's figures through the state layer.
    async fn figures(t: &TestHost, store: StoreId, snapshot: u64, reserved: u64, kept: u64) {
        t.stores
            .update(t.user, store, |r| {
                (r.snapshot_bytes, r.reserved_bytes, r.kept_bytes) = (snapshot, reserved, kept);
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn usage_sums_every_store_of_the_user_with_open_stores_overlaid() {
        let (_dir, t) = local(Some(100 * MIB)).await;
        // The record says 50 MiB, but the store has no file: once open it counts what this
        // process saw, nothing, and its record's kept snapshots.
        figures(&t, t.store, 50 * MIB, 7 * MIB, MIB).await;
        let app = t.new_store("app").await;
        figures(&t, app, 10 * MIB, 2 * MIB, MIB).await;
        // A shared app is an account of its own.
        let shared = t.new_store("shared").await;
        t.stores
            .update(t.user, shared, |r| {
                (r.shared, r.snapshot_bytes) = (true, 40 * MIB);
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
        t.backend.open(t.store, None).await.unwrap();
        let r = t.backend.reserve(t.store, MIB).await.unwrap();
        assert_eq!((r.granted, r.used, r.limit), (MIB, 15 * MIB, 100 * MIB));
    }

    #[tokio::test]
    async fn a_deleted_store_counts_until_it_is_erased() {
        let (_dir, t) = local(Some(100 * MIB)).await;
        let app = t.new_store("deleted").await;
        figures(&t, app, 10 * MIB, 0, 0).await;
        t.stores
            .mark_deleted(t.user, app, t.clock.now())
            .await
            .unwrap();
        t.backend.open(t.store, None).await.unwrap();
        let r = t.backend.reserve(t.store, MIB).await.unwrap();
        assert_eq!((r.granted, r.used), (MIB, 11 * MIB));
    }

    #[tokio::test]
    async fn a_grant_stops_at_the_limit() {
        let (_dir, t) = local(Some(10 * MIB)).await;
        let app = t.new_store("app").await;
        figures(&t, app, 9 * MIB, 0, 0).await;
        t.backend.open(t.store, None).await.unwrap();
        let r = t.backend.reserve(t.store, 4 * MIB).await.unwrap();
        assert_eq!((r.granted, r.used, r.limit), (MIB, 10 * MIB, 10 * MIB));
        let r = t.backend.reserve(t.store, 1).await.unwrap();
        assert_eq!((r.granted, r.used), (0, 10 * MIB));
        // Only the grant stays reserved.
        assert_eq!(t.backend.saves()[&t.store].reserved, MIB);
    }

    #[tokio::test]
    async fn flush_writes_snapshot_bytes() {
        let (_dir, t) = local(None).await;
        let ctx = t.ctx(crate::Permissions::READ_WRITE);
        let memory = serde_json::from_value(serde_json::json!({ "summary": "one" })).unwrap();
        t.host.store_memory(&ctx, memory, None).await.unwrap();
        assert!(t.host.save_all().await.is_empty());
        let file = fs::read_dir(t.backend.store_dir(t.store))
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .next()
            .unwrap();
        assert!(file > 0);
        let record = |t: &TestHost| {
            let stores = t.stores.clone();
            let store = t.store;
            async move { stores.get(store).await.unwrap().unwrap().value }
        };
        assert_eq!(record(&t).await.snapshot_bytes, 0, "not written before");
        t.backend.flush_records().await.unwrap();
        assert_eq!(record(&t).await.snapshot_bytes, file);
    }

    /// An ordinary save drops the marks that protect nothing, as the server's commit does:
    /// a mark whose only keeper's time is over stops counting toward the kept bytes.
    #[tokio::test]
    async fn an_ordinary_save_drops_marks_that_protect_nothing() {
        use knoggin_state::record::{Keeper, KeeperId, Mark, MarkKind};
        let (_dir, t) = local(None).await;
        let ctx = t.ctx(crate::Permissions::READ_WRITE);
        let memory = serde_json::from_value(serde_json::json!({ "summary": "one" })).unwrap();
        t.host.store_memory(&ctx, memory, None).await.unwrap();
        assert!(t.host.save_all().await.is_empty());
        t.stores
            .update(t.user, t.store, |r| {
                r.marks.push(Mark {
                    name: Newest {
                        generation: 0,
                        sequence: 1,
                    },
                    kind: MarkKind::Auto,
                    marked_ms: 1,
                    keep_until_ms: None,
                    delete_due_ms: None,
                    released: false,
                    keepers: vec![Keeper {
                        by: KeeperId::Set(uuid::Uuid::now_v7()),
                        operator: false,
                        at_ms: 1,
                        until_ms: Some(2),
                        request_id: None,
                    }],
                    counted_bytes: MIB,
                    owner_charge_id: None,
                    by_key: false,
                });
                r.kept_bytes = MIB;
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
        t.backend.flush_records().await.unwrap();
        let record = t.stores.get(t.store).await.unwrap().unwrap().value;
        assert!(record.newest.is_some());
        assert!(record.marks.is_empty(), "{:?}", record.marks);
        assert_eq!(record.kept_bytes, 0);
    }

    fn touch(dir: &Path, g: u64, s: u64) -> SnapshotName {
        let name = SnapshotName::new(g, s).unwrap();
        fs::write(dir.join(name.file_name()), b"x").unwrap();
        name
    }

    #[test]
    fn pick_takes_the_newest_at_or_above_the_floor_and_below_after() {
        let none = |_| false;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let pick_dir =
            |recorded: Option<SnapshotName>, after, target, skip: &dyn Fn(SnapshotName) -> bool| {
                let files = snapshot_files(dir).unwrap();
                let mut record = StoreRecord::new(
                    StoreId::from_bytes([1; 16]),
                    UserId::from_bytes([2; 16]),
                    knoggin_state::record::StoreKind::Personal,
                    "personal".to_owned(),
                    0,
                );
                record.newest = recorded.map(Newest::from);
                let generation = next_generation(&files, &record)?;
                pick(&files, recorded, None, after, target, skip)
                    .map(|path| (generation, path.last().map(|f| f.name)))
            };
        assert_eq!(pick_dir(None, None, None, &none), Ok((1, None)));
        let a = touch(dir, 1, 1);
        let b = touch(dir, 1, 2);
        let c = touch(dir, 2, 1);
        // Abandoned temporaries of either kind are cleaned up. Leave a fresh one alone.
        let stray = dir.join("0000000002-0000000002.kgs.tmp");
        let stray_change = dir.join("0000000002-0000000002.0000000002-0000000001.kgc.tmp");
        let writing = dir.join("0000000002-0000000003.kgs.tmp");
        for old in [&stray, &stray_change] {
            fs::write(old, b"x").unwrap();
            File::options()
                .write(true)
                .open(old)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - STRAY_TEMP_AGE)
                .unwrap();
        }
        fs::write(&writing, b"x").unwrap();
        assert_eq!(pick_dir(None, None, None, &none), Ok((3, Some(c))));
        assert!(!stray.exists());
        assert!(!stray_change.exists());
        assert!(writing.exists());
        assert_eq!(pick_dir(None, Some(c), None, &none).unwrap().1, Some(b));
        assert_eq!(pick_dir(Some(a), Some(b), None, &none).unwrap().1, Some(a));
        // Explicit restore can go back from the recorded newest.
        assert_eq!(pick_dir(Some(c), None, Some(a), &none).unwrap().1, Some(a));
        let skipped = |n: SnapshotName| n == c;
        assert_eq!(pick_dir(None, None, None, &skipped).unwrap().1, Some(b));
        let locked = BackendError::Locked(LockReason::SnapshotUnreadable);
        assert_eq!(
            pick_dir(None, None, Some(SnapshotName::new(1, 9).unwrap()), &none),
            Err(locked)
        );
        assert_eq!(pick_dir(Some(b), Some(b), None, &none), Err(locked));
        assert_eq!(pick(&[], Some(a), None, None, None, &none), Err(locked));
    }

    #[tokio::test]
    async fn a_panic_in_a_file_task_is_internal_and_a_cancel_unavailable() {
        let panicked = tokio::task::spawn_blocking(|| -> () { panic!("marker") })
            .await
            .unwrap_err();
        assert_eq!(joined(&panicked), BackendError::Internal);
        let task = tokio::spawn(std::future::pending::<()>());
        task.abort();
        let cancelled = task.await.unwrap_err();
        assert_eq!(joined(&cancelled), BackendError::Unavailable);
    }

    #[test]
    fn a_taken_name_is_refused_and_nothing_is_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let name = SnapshotName::new(1, 1).unwrap();
        write_file(
            tmp.path(),
            SnapshotFile { name, prev: None },
            [Ok(b"first".to_vec())].into_iter(),
        )
        .unwrap();
        let again = write_file(
            tmp.path(),
            SnapshotFile { name, prev: None },
            [Ok(b"second".to_vec())].into_iter(),
        );
        assert_eq!(again, Err(BackendError::NameTaken));
        assert_eq!(
            fs::read(tmp.path().join(name.file_name())).unwrap(),
            b"first"
        );
        assert!(!tmp.path().join(name.temp_file_name()).exists());
    }

    #[test]
    fn full_copies_and_changes_share_one_local_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let base = SnapshotName::new(1, 1).unwrap();
        let change = SnapshotFile {
            name: SnapshotName::new(1, 2).unwrap(),
            prev: Some(base),
        };
        let full = SnapshotFile {
            prev: None,
            ..change
        };
        let chunks = || [Ok(b"original".to_vec())].into_iter();

        write_file(dir, change, chunks()).unwrap();
        assert_eq!(
            write_file(dir, full, chunks()),
            Err(BackendError::NameTaken)
        );
        assert_eq!(fs::read(dir.join(change.file_name())).unwrap(), b"original");
        assert!(!dir.join(full.file_name()).exists());
        fs::remove_file(dir.join(change.file_name())).unwrap();

        write_file(dir, full, chunks()).unwrap();
        assert_eq!(
            write_file(dir, change, chunks()),
            Err(BackendError::NameTaken)
        );
        assert_eq!(fs::read(dir.join(full.file_name())).unwrap(), b"original");
        assert!(!dir.join(change.file_name()).exists());
        assert!(!dir.join(change.name.temp_file_name()).exists());
    }

    #[test]
    fn thinning_while_a_save_writes_its_file_leaves_that_save_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let older = touch(dir, 1, 1);
        let name = SnapshotName::new(1, 2).unwrap();
        let rules = ThinRules {
            newest: Some(older),
            retention_days: 7,
            ..ThinRules::default()
        };
        let now = crate::host::now().millis();
        // The second chunk is taken once the first is written: a pass runs in between, as
        // the daemon's minute pass can do the same while a store saves.
        let mut thinned = false;
        let chunks = [b"first".to_vec(), b"second".to_vec()]
            .into_iter()
            .map(|chunk| {
                if chunk == b"second" {
                    thin(dir, &list(dir).unwrap(), &rules, now, &[]).unwrap();
                    thinned = true;
                }
                Ok(chunk)
            });
        write_file(dir, SnapshotFile { name, prev: None }, chunks).unwrap();
        assert!(thinned);
        assert_eq!(
            fs::read(dir.join(name.file_name())).unwrap(),
            b"firstsecond"
        );
        assert!(!dir.join(name.temp_file_name()).exists());
        assert!(dir.join(older.file_name()).exists());
    }

    /// A file of `dir` named `g`-`s`, last written `age_ms` before `now_ms`.
    fn aged(dir: &Path, g: u64, s: u64, now_ms: i64, age_ms: i64) -> SnapshotName {
        let name = touch(dir, g, s);
        let at = UNIX_EPOCH + Duration::from_millis(u64::try_from(now_ms - age_ms).unwrap());
        File::options()
            .write(true)
            .open(dir.join(name.file_name()))
            .unwrap()
            .set_modified(at)
            .unwrap();
        name
    }

    fn listed_names(dir: &Path) -> Vec<SnapshotName> {
        snapshot_files(dir)
            .unwrap()
            .into_iter()
            .map(|f| f.name)
            .collect()
    }

    #[test]
    fn local_retention_equals_the_servers_windows() {
        const MIN: i64 = 60_000;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // 2026-11-20 12:00 UTC: the windows below do not depend on the hour of the run.
        let now = 1_795_176_000_000;
        // Six in the last ten minutes, two in an hour 3 hours ago, two days back, and one
        // past the 7 days.
        let mut all = Vec::new();
        for (s, age) in [
            (1, 40 * 24 * 60),
            (2, 2 * 24 * 60 + 5),
            (3, 2 * 24 * 60),
            (4, 3 * 60 + 20),
            (5, 3 * 60 + 10),
        ] {
            all.push(aged(dir, 1, s, now, age * MIN));
        }
        for s in 6..=11 {
            all.push(aged(dir, 1, s, now, (12 - i64::try_from(s).unwrap()) * MIN));
        }
        let rules = ThinRules {
            newest: Some(all[10]),
            retention_days: 7,
            ..ThinRules::default()
        };
        let labels = snapshot::thin(&list(dir).unwrap(), &rules, Timestamp::from_millis(now));
        let mut expected: Vec<SnapshotName> = list(dir)
            .unwrap()
            .iter()
            .zip(&labels)
            .filter(|(_, l)| l.is_some())
            .map(|(o, _)| o.name)
            .collect();
        expected.sort();
        thin(dir, &list(dir).unwrap(), &rules, now, &[]).unwrap();
        let mut left = listed_names(dir);
        left.sort();
        assert_eq!(left, expected);
        // The newest of the last ten minutes, of the hour 3 hours ago and of the day 2
        // days ago; nothing past the 7 days.
        assert_eq!(left, vec![all[2], all[4], all[10]]);
    }

    #[test]
    fn local_retention_on_chains_uses_the_shared_floor_and_windows() {
        use knoggin_core::snapshot::RetainedBecause;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let now = 1_795_176_000_000;
        let base = aged(dir, 1, 1, now, 30 * MILLIS_PER_DAY);
        let obsolete = aged(dir, 1, 2, now, 30 * MILLIS_PER_DAY);
        let floor = aged(dir, 2, 1, now, 3 * MILLIS_PER_DAY);
        let change = |generation, prev, age| {
            let name = aged(dir, generation, 1, now, age);
            fs::rename(
                dir.join(name.file_name()),
                dir.join(
                    SnapshotFile {
                        name,
                        prev: Some(prev),
                    }
                    .file_name(),
                ),
            )
            .unwrap();
            name
        };
        let newest = change(3, base, 0);
        let waiting = change(4, obsolete, 2 * MILLIS_PER_DAY);
        let highest = aged(dir, 5, 1, now, 0);
        let rules = ThinRules {
            newest: Some(newest),
            floor: Some(floor),
            retention_days: 7,
            ..ThinRules::default()
        };
        let files = list(dir).unwrap();
        let labels = snapshot::thin(&files, &rules, Timestamp::from_millis(now));
        assert_eq!(
            files.iter().map(|f| f.name).zip(labels).collect::<Vec<_>>(),
            vec![
                (highest, Some(RetainedBecause::Newest)),
                (waiting, Some(RetainedBecause::Waiting)),
                (newest, Some(RetainedBecause::Newest)),
                (floor, Some(RetainedBecause::Daily)),
                (obsolete, None),
                (base, Some(RetainedBecause::Chain)),
            ]
        );
        assert_eq!(thin(dir, &files, &rules, now, &[]).unwrap(), vec![obsolete]);
        assert_eq!(
            listed_names(dir),
            vec![highest, waiting, newest, floor, base]
        );
        assert!(
            thin(
                dir,
                &list(dir).unwrap(),
                &rules,
                now + 7 * MILLIS_PER_DAY,
                &[]
            )
            .unwrap()
            .contains(&waiting)
        );
        assert_eq!(listed_names(dir), vec![highest, newest, base]);
    }

    #[test]
    fn a_thinning_pass_deletes_highest_name_first() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let now = crate::host::now().millis();
        let names: Vec<_> = (1..=5)
            .map(|s| aged(dir, 1, s, now, 30 * MILLIS_PER_DAY))
            .collect();
        let rules = ThinRules {
            newest: Some(names[4]),
            retention_days: 7,
            ..ThinRules::default()
        };
        let removed = thin(dir, &list(dir).unwrap(), &rules, now, &[]).unwrap();
        assert_eq!(removed, vec![names[3], names[2], names[1], names[0]]);
        assert_eq!(listed_names(dir), vec![names[4]]);
        // A floor removes what is below it; the highest always stays.
        touch(dir, 2, 1);
        let floored = ThinRules {
            floor: Some(SnapshotName::new(9, 1).unwrap()),
            newest: None,
            ..rules
        };
        thin(dir, &list(dir).unwrap(), &floored, now, &[]).unwrap();
        assert_eq!(listed_names(dir), vec![SnapshotName::new(2, 1).unwrap()]);
    }
}
