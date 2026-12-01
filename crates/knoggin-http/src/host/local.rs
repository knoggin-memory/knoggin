// SPDX-License-Identifier: AGPL-3.0-only
//! `LocalBackend`: snapshot files under `<data dir>/stores/<store id>/`, each sealed with
//! the data key of the open that wrote it, which its header carries wrapped by the local
//! key provider. Every open makes a new data key.
//!
//! A save that holds a new forget writes the store record at once (`note_forget` and
//! `newest` in one update); other saves reach the record within a minute. Thinning runs
//! after every save, at open and from `thin_all`: the record's forget rules first, so
//! older files go 24 to 25 hours after a forget, then the 3 newest files and one per day.
//!
//! With a storage limit (`set_quota`), the store sizes and reservations live in memory
//! under one mutex: usage is every store of the user, the open ones by their figures here,
//! the others by their records. There is no hard line locally: every program running as
//! the user can write the data folder.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use knoggin_core::snapshot::{SnapshotName, ThinRules};
use knoggin_core::time::{MILLIS_PER_DAY, Timestamp};
use knoggin_core::{Sensitive, StoreId, UserId};
use knoggin_crypto::container::{self, ContainerError, Header};
use knoggin_crypto::{KeyError, KeyProvider, KeyScope};
use knoggin_state::record::{Account, Newest, StoreRecord};
use knoggin_state::{Clock, StateError, Stores};

use super::backend::{
    BackendError, OpenedStore, Reserved, SealedSnapshot, SnapshotSource, header_key,
};
use crate::error::LockReason;

/// How many of a store's newest files are always kept.
const KEEP_NEWEST: usize = 3;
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
    last: Option<LastSave>,
    /// The size of the newest snapshot file.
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
    /// The file's size.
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
        let dirty: Vec<(StoreId, UserId, LastSave)> = self
            .saves()
            .iter()
            .filter_map(|(id, t)| {
                let last = t.last.clone()?;
                let changed = t.recorded != Some(last.name) || last.forget_epoch > t.forget_epoch;
                changed.then_some((*id, t.user, last))
            })
            .collect();
        for (id, user, save) in dirty {
            self.write_record(id, user, &save).await?;
        }
        Ok(())
    }

    /// One save into the record: `note_forget` and `newest` in one update. `newest` only
    /// rises, so a flush that races a later save never lowers it.
    async fn write_record(
        &self,
        id: StoreId,
        user: UserId,
        save: &LastSave,
    ) -> Result<(), StateError> {
        let now = (self.clock)();
        let name = Newest::from(save.name);
        self.records
            .update(user, id, |r| {
                r.note_forget(name, save.forget_epoch, now);
                if r.newest.is_some_and(|n| n >= name) {
                    return Ok::<(), StateError>(());
                }
                r.newest = Some(name);
                r.snapshot_bytes = save.len;
                r.memory_count = save.memory_count;
                r.namespace_count = save.namespace_count;
                r.last_write_ms = save.last_write_ms;
                r.last_write_client = save.last_write_client.clone().map(Sensitive::new);
                Ok(())
            })
            .await?;
        if let Some(t) = self.saves().get_mut(&id) {
            t.recorded = t.recorded.max(Some(save.name));
            t.forget_epoch = t.forget_epoch.max(save.forget_epoch);
        }
        Ok(())
    }

    fn saves(&self) -> std::sync::MutexGuard<'_, HashMap<StoreId, Tracked>> {
        self.saves.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes an open, which counts the store at the size of the file it loads with nothing
    /// reserved.
    fn remember_open(
        &self,
        store: StoreId,
        record: &StoreRecord,
        recorded: Option<SnapshotName>,
        size: u64,
    ) {
        let mut saves = self.saves();
        let t = saves.entry(store).or_insert(Tracked {
            user: record.user_id,
            recorded,
            forget_epoch: record.forget_epoch,
            last: None,
            snapshot_bytes: 0,
            reserved: 0,
        });
        t.user = record.user_id;
        t.recorded = t.recorded.max(recorded);
        t.forget_epoch = t.forget_epoch.max(record.forget_epoch);
        (t.snapshot_bytes, t.reserved) = (size, 0);
    }

    /// Thins one store's files by its record at `now_ms`. Thinning is tidying: a failure is
    /// logged and the next pass tries again.
    async fn thin_store(&self, record: &StoreRecord, now_ms: i64) {
        let dir = self.store_dir(record.id);
        let newest = record.newest.and_then(Newest::name);
        let floor = record.floor_at(now_ms).and_then(Newest::name);
        let pending = record.not_due_firsts(now_ms);
        let retention_days = self.retention_days;
        let thinned = tokio::task::spawn_blocking(move || {
            let rules = ThinRules {
                newest,
                floor,
                pending: &pending,
                retention_days,
                ..ThinRules::default()
            };
            thin(&dir, &rules, now_ms)
        })
        .await;
        match thinned {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(kind = ?e.kind(), "removing old snapshot files failed"),
            Err(e) => {
                joined(&e);
            }
        }
    }

    /// Thins every store folder that has a record whose store is not marked deleted, by
    /// the record's rules at `now_ms`. The daemon runs it at start and with every erase
    /// step, so a purge that fell due while the daemon was stopped happens at its next run.
    pub async fn thin_all(&self, now_ms: i64) {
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
            match self.records.get(id).await {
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
        let floor = record.newest.and_then(Newest::name);
        if after.is_none() {
            // `pick` then takes the highest name, which thinning always keeps.
            self.thin_store(&record, (self.clock)()).await;
        }
        let dir = self.store_dir(store);
        let (generation, snapshot, header, size) = tokio::task::spawn_blocking(move || {
            let (generation, snapshot, header) = pick(&dir, floor, after)?;
            let size = snapshot.as_ref().map_or(0, |s| {
                fs::metadata(dir.join(s.name.file_name())).map_or(0, |m| m.len())
            });
            Ok::<_, BackendError>((generation, snapshot, header, size))
        })
        .await
        .map_err(|e| joined(&e))??;
        let key_failed = |e: KeyError| match e {
            KeyError::UnknownMasterKey { .. } => BackendError::Locked(LockReason::MasterKeyMissing),
            _ => BackendError::Unavailable,
        };
        // The key that reads the snapshot comes from its own header.
        let read_key = match (snapshot.as_ref().map(|s| s.name), header) {
            (Some(name), Some(header)) => {
                let key = header_key(&*self.keys, store, name, &header)
                    .await
                    .map_err(key_failed)?;
                if key.is_none() {
                    // The host counts the failed snapshot when it falls back.
                    tracing::warn!(
                        store_id = %store,
                        snapshot = %name,
                        kind = "header_key",
                        "a snapshot's header gives no key"
                    );
                }
                key
            }
            _ => None,
        };
        // A new data key for what this open writes.
        let scope = KeyScope { store, generation };
        let (key, wrapped) = self.keys.generate(scope).await.map_err(key_failed)?;
        self.remember_open(store, &record, floor, size);
        Ok(OpenedStore {
            key,
            wrapped,
            read_key,
            generation,
            next_sequence: 1,
            restore: false,
            forget_epoch: record.forget_epoch,
            quota_limit: self.quota(),
            snapshot,
        })
    }

    async fn save(&self, store: StoreId, snapshot: SealedSnapshot) -> Result<(), BackendError> {
        let dir = self.store_dir(store);
        let SealedSnapshot {
            name,
            chunks,
            len,
            memory_count,
            namespace_count,
            last_write_at,
            last_write_client,
            forget_epoch,
            room,
            ..
        } = snapshot;
        tokio::task::spawn_blocking(move || write_file(&dir, name, chunks))
            .await
            .map_err(|e| joined(&e))??;
        let save = LastSave {
            name,
            memory_count,
            namespace_count,
            last_write_ms: last_write_at.map(|t| t.millis()),
            last_write_client,
            forget_epoch,
            len,
        };
        // The commit: the store counts at the file's size, keeping reserved at most the
        // room it held beyond it.
        let lock = match &room {
            Some(room) => Some(room.lock().await),
            None => None,
        };
        let keep = lock.as_ref().map_or(0, |l| l.keep());
        let holds_forget = self.saves().get_mut(&store).map(|t| {
            t.last = Some(save.clone());
            let counted = t.snapshot_bytes.saturating_add(t.reserved);
            (t.snapshot_bytes, t.reserved) = (len, keep.min(counted.saturating_sub(len)));
            (t.user, forget_epoch > t.forget_epoch)
        });
        if let Some(lock) = lock {
            lock.committed();
        }
        // A new forget reaches the record now, so an unreadable newest file locks the store
        // instead of falling back to a file that still holds the memory. If the write fails
        // the save still stands; the next flush writes it within a minute.
        if let Some((user, true)) = holds_forget
            && let Err(e) = self.write_record(store, user, &save).await
        {
            state_error(&e);
        }
        if let Ok(Some(record)) = self.records.get(store).await {
            self.thin_store(&record.value, (self.clock)()).await;
        }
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

/// The store's snapshot names, highest first, after removing stray `.tmp` files.
fn names(dir: &Path) -> io::Result<Vec<SnapshotName>> {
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
        if text.ends_with(".kgs.tmp") {
            remove_stray(&entry)?;
        } else if let Ok(name) = SnapshotName::from_file_name(text) {
            out.push(name);
        }
    }
    out.sort_unstable_by(|a, b| b.cmp(a));
    Ok(out)
}

/// Removes a temporary snapshot file that no save is writing any more: one untouched for
/// [`STRAY_TEMP_AGE`]. The daemon's hourly pass can run while a store saves, and must not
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

/// The generation of this open, the snapshot to load and its header (`None` when it does
/// not parse), including when a snapshot is missing on a local install.
fn pick(
    dir: &Path,
    floor: Option<SnapshotName>,
    after: Option<SnapshotName>,
) -> Result<(u64, Option<SnapshotSource>, Option<Header>), BackendError> {
    let io_error = |e: io::Error| {
        tracing::warn!(kind = ?e.kind(), "reading the store folder failed");
        BackendError::Unavailable
    };
    let all = names(dir).map_err(io_error)?;
    let generation = all.first().map_or(1, |n| n.generation().saturating_add(1));
    if SnapshotName::new(generation, 1).is_err() {
        return Err(BackendError::Unavailable);
    }
    let chosen = all
        .iter()
        .copied()
        .filter(|n| floor.is_none_or(|f| *n >= f))
        .find(|n| after.is_none_or(|a| *n < a));
    let Some(name) = chosen else {
        // Never an empty store over data that should exist or that could not be read.
        if after.is_some() || floor.is_some() {
            return Err(BackendError::Locked(LockReason::SnapshotUnreadable));
        }
        return Ok((generation, None, None));
    };
    let mut file = File::open(dir.join(name.file_name())).map_err(io_error)?;
    // The host reads the header again from the start.
    let header = match container::read_header_from(&mut file) {
        Ok(header) => Some(header),
        Err(ContainerError::Io(e)) => return Err(io_error(e)),
        Err(_) => None,
    };
    file.rewind().map_err(io_error)?;
    Ok((
        generation,
        Some(SnapshotSource {
            name,
            reader: Box::new(BufReader::new(file)),
        }),
        header,
    ))
}

/// The write steps: a temporary file, `sync_all`, a hard link that fails if the name
/// exists, removing the temporary file, syncing the folder.
fn write_file(
    dir: &Path,
    name: SnapshotName,
    chunks: impl Iterator<Item = Result<Vec<u8>, knoggin_crypto::container::ContainerError>>,
) -> Result<(), BackendError> {
    let failed = |e: io::Error| {
        tracing::warn!(kind = ?e.kind(), "writing a snapshot file failed");
        BackendError::Unavailable
    };
    make_dir(dir).map_err(failed)?;
    let tmp = dir.join(name.temp_file_name());
    let path = dir.join(name.file_name());
    if path.exists() {
        return Err(BackendError::NameTaken);
    }
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(failed)?;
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

/// Local retention: rules 1 to 8 of the server's `thin` (the highest and the recorded
/// newest stay, nothing below the floor stays, the undo point of a forget that is not due
/// stays), then the 3 newest files and the newest file of each of the last
/// `retention_days` UTC days by modification time. Files go highest name first; a file
/// another pass removed first is skipped.
fn thin(dir: &Path, rules: &ThinRules<'_>, now_ms: i64) -> io::Result<()> {
    let all = names(dir)?;
    let decided = rules.decide(&all, Timestamp::from_millis(now_ms));
    let today = now_ms.div_euclid(MILLIS_PER_DAY);
    let mut kept_days = Vec::new();
    for (index, (name, decided)) in all.iter().zip(decided).enumerate() {
        let path = dir.join(name.file_name());
        let modified = match fs::metadata(&path).and_then(|m| m.modified()) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let day = modified
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .div_euclid(MILLIS_PER_DAY);
        // `all` is highest first, so the first file seen of a day is its newest.
        let daily = today - day < i64::from(rules.retention_days) && !kept_days.contains(&day);
        if daily {
            kept_days.push(day);
        }
        let keep = match decided {
            Some(label) => label.is_some(),
            None => index < KEEP_NEWEST || daily,
        };
        if keep {
            continue;
        }
        match fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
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

    fn touch(dir: &Path, g: u64, s: u64) -> SnapshotName {
        let name = SnapshotName::new(g, s).unwrap();
        fs::write(dir.join(name.file_name()), b"x").unwrap();
        name
    }

    #[test]
    fn pick_takes_the_newest_at_or_above_the_floor_and_below_after() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(matches!(pick(dir, None, None), Ok((1, None, None))));
        let a = touch(dir, 1, 1);
        let b = touch(dir, 1, 2);
        let c = touch(dir, 2, 1);
        // One left by a save that ended long ago, and one a save may still be writing.
        let stray = dir.join("0000000002-0000000002.kgs.tmp");
        let writing = dir.join("0000000002-0000000003.kgs.tmp");
        fs::write(&stray, b"x").unwrap();
        fs::write(&writing, b"x").unwrap();
        File::options()
            .write(true)
            .open(&stray)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - STRAY_TEMP_AGE)
            .unwrap();
        let (generation, snap, _) = pick(dir, None, None).unwrap();
        assert_eq!((generation, snap.unwrap().name), (3, c));
        assert!(!stray.exists());
        assert!(writing.exists());
        assert_eq!(pick(dir, None, Some(c)).unwrap().1.unwrap().name, b);
        assert_eq!(pick(dir, Some(a), Some(b)).unwrap().1.unwrap().name, a);
        assert!(matches!(
            pick(dir, Some(b), Some(b)),
            Err(BackendError::Locked(LockReason::SnapshotUnreadable))
        ));
        let empty = tempfile::tempdir().unwrap();
        assert!(matches!(
            pick(empty.path(), Some(a), None),
            Err(BackendError::Locked(LockReason::SnapshotUnreadable))
        ));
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
        write_file(tmp.path(), name, [Ok(b"first".to_vec())].into_iter()).unwrap();
        let again = write_file(tmp.path(), name, [Ok(b"second".to_vec())].into_iter());
        assert_eq!(again, Err(BackendError::NameTaken));
        assert_eq!(
            fs::read(tmp.path().join(name.file_name())).unwrap(),
            b"first"
        );
        assert!(!tmp.path().join(name.temp_file_name()).exists());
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
        // the daemon's hourly one can while a store saves.
        let mut thinned = false;
        let chunks = [b"first".to_vec(), b"second".to_vec()]
            .into_iter()
            .map(|chunk| {
                if chunk == b"second" {
                    thin(dir, &rules, now).unwrap();
                    thinned = true;
                }
                Ok(chunk)
            });
        write_file(dir, name, chunks).unwrap();
        assert!(thinned);
        assert_eq!(
            fs::read(dir.join(name.file_name())).unwrap(),
            b"firstsecond"
        );
        assert!(!dir.join(name.temp_file_name()).exists());
        assert!(dir.join(older.file_name()).exists());
    }

    #[test]
    fn thinning_keeps_three_newest_one_per_day_and_the_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let names: Vec<_> = (1..=6).map(|s| touch(dir, 1, s)).collect();
        // All are from today: the 3 newest stay, today's newest is among them, and the
        // recorded one stays.
        let now = crate::host::now().millis();
        let rules = ThinRules {
            newest: Some(names[0]),
            retention_days: 7,
            ..ThinRules::default()
        };
        thin(dir, &rules, now).unwrap();
        let mut left = super::names(dir).unwrap();
        left.sort();
        assert_eq!(left, vec![names[0], names[3], names[4], names[5]]);
        // Seen from 30 days on, no file is in a daily window.
        let later = ThinRules {
            newest: None,
            ..rules
        };
        thin(dir, &later, now + 30 * MILLIS_PER_DAY).unwrap();
        assert_eq!(super::names(dir).unwrap().len(), 3);
        // A floor removes files the 3-newest rule would keep; the highest always stays.
        let floored = ThinRules {
            floor: Some(SnapshotName::new(9, 1).unwrap()),
            ..later
        };
        thin(dir, &floored, now).unwrap();
        assert_eq!(super::names(dir).unwrap(), vec![names[5]]);
    }
}
