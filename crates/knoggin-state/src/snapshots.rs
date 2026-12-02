// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot sets and scope restore jobs. A store's mark, rather than the set, holds
//! membership. Restore picks have their own items so a server job can page them.

use std::{fmt, sync::Arc};

use knoggin_core::{Sensitive, StoreId, UserId, snapshot::HOUR_MS, time::MILLIS_PER_DAY};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::record::{Actor, Keeper, Newest, Record, Versioned, cond_of, decode, decode_plain};
use crate::{Cond, FieldKeys, Item, StateDb, StateError, Write, keys, typed};

/// The scope recorded by a set or restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotScope {
    /// A person's private stores.
    User(UserId),
    /// The whole server.
    Server,
}

impl fmt::Display for SnapshotScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User(user) => user.fmt(f),
            Self::Server => f.write_str("server"),
        }
    }
}

/// A set's current operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetState {
    /// Saving the stores and marking their points.
    Running,
    /// Set creation or the last edit has completed.
    Done,
    /// Changing its keepers.
    Editing,
    /// Removing its keepers.
    Removing,
}

/// The set record. Its name and note are field sealed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotSet {
    /// Set ID.
    pub id: Uuid,
    /// Owner or whole server.
    pub scope: SnapshotScope,
    /// Custom name.
    pub name: Option<Sensitive<String>>,
    /// Custom note.
    pub note: Option<Sensitive<String>>,
    /// Who made the set.
    pub by: Actor,
    /// When the set was started.
    pub at_ms: i64,
    /// Most recent report from the operation changing this set.
    pub changed_ms: i64,
    /// When its marks stop holding points unless kept.
    pub until_ms: i64,
    /// Whether the set keeps its points until released.
    pub kept: bool,
    /// Current operation.
    pub state: SetState,
    /// Number of stores that have a point.
    pub stores: u64,
    /// Store IDs saved by older set writers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<StoreId>,
    /// Number of failed stores.
    pub failed_count: u64,
    /// The current operation's failure rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_run: Option<Uuid>,
    /// The requested keep mode until capture or editing has finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_keep: Option<bool>,
}

impl Record for SnapshotSet {
    const SEALED: &'static [&'static str] = &["name", "note"];
}

impl SnapshotSet {
    /// A set can be removed after the worker that was changing it stops.
    pub fn busy_at(&self, now_ms: i64) -> bool {
        self.state != SetState::Done && now_ms.saturating_sub(self.changed_ms) < 5 * 60_000
    }
}

/// A single failed store in a set operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetFailure {
    /// The store that could not be changed.
    pub store: StoreId,
    /// The reason the operation was refused.
    pub reason: String,
}

impl Record for SetFailure {}

#[derive(Clone, Serialize, Deserialize)]
struct SetGate {
    latest: Uuid,
    at_ms: i64,
}

impl Record for SetGate {}

/// A set reservation was refused.
#[derive(Debug)]
pub enum SetRefused {
    /// Another set is being saved.
    Running,
    /// Time until the next set, in milliseconds.
    Rate(i64),
    /// The scope is at its set limit.
    Limit,
    /// A database operation failed.
    State(StateError),
}

impl From<StateError> for SetRefused {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}

/// The job's selected time or snapshot set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeTarget {
    /// Every store's latest point at or before this time.
    At(i64),
    /// Each store's point in this set.
    Set(Uuid),
}

/// A scope job's stored status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// The worker is calculating a preview or applying it.
    Running,
    /// The worker processed every store.
    Done,
    /// The worker could not complete the job.
    Failed,
}

/// Counts for the whole job, including results outside the first page.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ScopeTotals {
    /// Stores examined.
    pub stores: u64,
    /// Restores that already finished.
    pub restored: u64,
    /// Restores waiting for their store to open.
    pub waiting: u64,
    /// A preview's picks that would be restored.
    pub ready: u64,
    /// Stores already at this point.
    pub unchanged: u64,
    /// Stores skipped, by reason.
    pub skipped: std::collections::BTreeMap<String, u64>,
    /// Stores whose restore failed.
    pub failed: u64,
}

/// A preview, execution or undo of a scope restore.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopeRestore {
    /// Job ID.
    pub id: Uuid,
    /// Where the operation runs.
    pub scope: SnapshotScope,
    /// What the operation restores.
    pub target: ScopeTarget,
    /// Who requested it.
    pub by: Actor,
    /// When it was requested.
    pub at_ms: i64,
    /// Whether this is a preview.
    pub dry_run: bool,
    /// Forgotten memories may be brought back.
    pub undo_forgets: bool,
    /// The preview confirmed by this run.
    pub preview: Option<Uuid>,
    /// The execution this job undoes.
    pub undoes: Option<Uuid>,
    /// The execution of this preview or the undo of this execution.
    pub execution: Option<Uuid>,
    /// The current worker's fence, replaced if it stops heartbeating.
    pub worker: Uuid,
    /// The time the worker last checked in.
    pub heartbeat_ms: i64,
    /// Current status.
    pub state: JobState,
    /// Completion time.
    pub finished_ms: Option<i64>,
    /// Summary of the processed stores.
    pub totals: ScopeTotals,
}

impl Record for ScopeRestore {}

/// Per-store job outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickState {
    /// The preview picked a point.
    Ready,
    /// Already at the selected state.
    Unchanged,
    /// The store was skipped.
    Skipped,
    /// A restore has been recorded.
    Waiting,
    /// The restore finished.
    Done,
    /// A waiting restore was cancelled by undo.
    Cancelled,
    /// The store failed to restore.
    Failed,
}

/// The pick for one store. Store names are read from the store, where they are sealed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopePick {
    /// Which store this concerns.
    pub store: StoreId,
    /// The selected point, when there is one.
    pub point: Option<Newest>,
    /// File time of the selected point.
    pub taken_ms: Option<i64>,
    /// Whether the point holds forgotten memories.
    pub forgotten: bool,
    /// Outcome on this store.
    pub state: PickState,
    /// The reason for a skip or failure.
    pub reason: Option<String>,
    /// The restore written to this store.
    pub restore: Option<Uuid>,
    /// The exact keeper that authorized a set pick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keeper: Option<Keeper>,
}

impl Record for ScopePick {}

impl ScopeTotals {
    /// Adds a store to the totals.
    pub fn add(&mut self, pick: &ScopePick) {
        self.stores += 1;
        match pick.state {
            PickState::Ready => self.ready += 1,
            PickState::Unchanged => self.unchanged += 1,
            PickState::Skipped => {
                *self
                    .skipped
                    .entry(pick.reason.as_deref().unwrap_or("unknown").into())
                    .or_default() += 1;
            }
            PickState::Waiting => self.waiting += 1,
            PickState::Done | PickState::Cancelled => self.restored += 1,
            PickState::Failed => self.failed += 1,
        }
    }
}

/// Job and set storage, shared by the daemon, router and direct operator commands.
#[derive(Debug, Clone)]
pub struct SnapshotScopes {
    db: Arc<dyn StateDb>,
    fields: Arc<FieldKeys>,
}

impl SnapshotScopes {
    /// The state database and its field keys.
    pub fn new(db: Arc<dyn StateDb>, fields: Arc<FieldKeys>) -> Self {
        Self { db, fields }
    }

    /// Store IDs that may still have a keeper, including stores pending deletion.
    pub async fn cleanup_stores(&self, scope: SnapshotScope) -> Result<Vec<StoreId>, StateError> {
        let mut ids = Vec::new();
        match scope {
            SnapshotScope::User(user) => {
                for item in typed::read_all(&*self.db, &keys::user_stores(user), "").await? {
                    ids.push(store_id(&item.sk)?);
                }
            }
            SnapshotScope::Server => {
                // The store ID index does not move when the owner changes.
                let mut after: Option<(String, String)> = None;
                loop {
                    let page = self
                        .db
                        .scan(
                            after.as_ref().map(|(pk, sk)| (pk.as_str(), sk.as_str())),
                            100,
                        )
                        .await?;
                    for item in &page {
                        if item.sk == keys::ONE
                            && let Some(id) = item.pk.strip_prefix(keys::STORE_PREFIX)
                        {
                            ids.push(store_id(id)?);
                        }
                    }
                    if page.len() < 100 {
                        break;
                    }
                    after = page.into_iter().last().map(|item| (item.pk, item.sk));
                }
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    /// The live sets of a scope.
    pub async fn sets(
        &self,
        scope: SnapshotScope,
    ) -> Result<Vec<Versioned<SnapshotSet>>, StateError> {
        typed::read_all(&*self.db, &keys::snapshot_sets(scope), "")
            .await?
            .into_iter()
            .filter(|i| i.sk != keys::ONE)
            .map(|i| decode(Some(&self.fields), i))
            .collect()
    }

    /// One set of this scope.
    pub async fn set(
        &self,
        scope: SnapshotScope,
        id: Uuid,
    ) -> Result<Option<Versioned<SnapshotSet>>, StateError> {
        typed::read(
            &*self.db,
            Some(&self.fields),
            &keys::snapshot_sets(scope),
            &id.to_string(),
        )
        .await
    }

    /// Reserves the scope's one Snapshot now job and its position within the limit.
    pub async fn start_set(
        &self,
        set: &SnapshotSet,
        max: usize,
        gap_ms: i64,
    ) -> Result<(), SetRefused> {
        let pk = keys::snapshot_sets(set.scope);
        for _ in 0..typed::RETRIES {
            let gate: Option<Versioned<SetGate>> =
                typed::read(&*self.db, None, &pk, keys::ONE).await?;
            if let Some(gate) = &gate {
                let g = &gate.value;
                if self.set(set.scope, g.latest).await?.is_some_and(|last| {
                    last.value.state == SetState::Running && last.value.busy_at(set.at_ms)
                }) {
                    return Err(SetRefused::Running);
                }
                let wait = g.at_ms.saturating_add(gap_ms).saturating_sub(set.at_ms);
                if wait > 0 {
                    return Err(SetRefused::Rate(wait));
                }
            }
            if self.sets(set.scope).await?.len() >= max {
                return Err(SetRefused::Limit);
            }
            let writes = vec![
                typed::put(
                    None,
                    pk.clone(),
                    keys::ONE.into(),
                    &SetGate {
                        latest: set.id,
                        at_ms: set.at_ms,
                    },
                    gate.as_ref(),
                    cond_of(gate.as_ref()),
                    None,
                )?,
                self.set_write(set, None)?,
            ];
            match self.db.write(writes).await {
                Ok(()) => return Ok(()),
                Err(StateError::Conflict) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(StateError::Unavailable("The set list kept changing".into()).into())
    }

    fn set_expiry(set: &SnapshotSet) -> Option<i64> {
        match set.state {
            SetState::Running if !set.kept && set.pending_keep != Some(true) => {
                Some(set.until_ms.max(set.at_ms.saturating_add(HOUR_MS)))
            }
            SetState::Done if !set.kept => Some(set.until_ms),
            _ => None,
        }
    }

    fn set_write(
        &self,
        set: &SnapshotSet,
        previous: Option<&Versioned<SnapshotSet>>,
    ) -> Result<Write, StateError> {
        typed::put(
            Some(&self.fields),
            keys::snapshot_sets(set.scope),
            set.id.to_string(),
            set,
            previous,
            cond_of(previous),
            Self::set_expiry(set),
        )
    }

    /// Updates the set if it still has the expected version.
    pub async fn save_set(
        &self,
        set: &SnapshotSet,
        previous: &Versioned<SnapshotSet>,
    ) -> Result<Versioned<SnapshotSet>, StateError> {
        let w = self.set_write(set, Some(previous))?;
        let after = typed::after_put(set.clone(), &w, Some(previous.version));
        self.db.write(vec![w]).await?;
        Ok(after)
    }

    /// Saves a bounded batch of failures with its set's progress.
    pub async fn save_set_batch(
        &self,
        set: &SnapshotSet,
        previous: &Versioned<SnapshotSet>,
        failures: &[SetFailure],
    ) -> Result<Versioned<SnapshotSet>, StateError> {
        let header = self.set_write(set, Some(previous))?;
        let after = typed::after_put(set.clone(), &header, Some(previous.version));
        let mut writes = vec![header];
        let run = set
            .failure_run
            .ok_or(StateError::Invalid("missing set operation"))?;
        for failure in failures {
            writes.push(typed::put(
                None,
                keys::set_failures(set.scope),
                format!("{}/{run}/{}", set.id, failure.store),
                failure,
                None,
                Cond::Any,
                after.expires_ms,
            )?);
        }
        self.db.write(writes).await?;
        Ok(after)
    }

    /// A page of failures from the set's most recent operation.
    pub async fn set_failures(
        &self,
        set: &SnapshotSet,
        after: Option<StoreId>,
        limit: usize,
    ) -> Result<Vec<SetFailure>, StateError> {
        let Some(run) = set.failure_run else {
            let mut failed = set.failed.clone();
            failed.sort_unstable();
            return Ok(failed
                .into_iter()
                .filter(|id| after.is_none_or(|a| *id > a))
                .take(limit)
                .map(|store| SetFailure {
                    store,
                    reason: "unknown".into(),
                })
                .collect());
        };
        let prefix = format!("{}/{run}/", set.id);
        let cursor = after.map(|id| format!("{prefix}{id}"));
        self.db
            .query(
                &keys::set_failures(set.scope),
                &prefix,
                limit,
                cursor.as_deref(),
            )
            .await?
            .into_iter()
            .map(|item| decode_plain(item).map(|record: Versioned<SetFailure>| record.value))
            .collect()
    }

    /// Drains the old outcome before a new generation can be published.
    /// An interrupted drain leaves the remaining rows addressable at their current count.
    pub async fn drain_set_failures(
        &self,
        current: &Versioned<SnapshotSet>,
    ) -> Result<Versioned<SnapshotSet>, StateError> {
        let mut current = current.clone();
        let pk = keys::set_failures(current.value.scope);
        let prefix = format!("{}/", current.value.id);
        let active = current
            .value
            .failure_run
            .map(|run| format!("{prefix}{run}/"));
        let limit = crate::MAX_WRITES - 1;
        let mut cursor = None;
        loop {
            // Include rows left unreachable by an older writer as well as the current run.
            let rows = self
                .db
                .query(&pk, &prefix, limit, cursor.as_deref())
                .await?;
            if rows.is_empty() {
                return Ok(current);
            }
            cursor = rows.last().map(|row| row.sk.clone());
            let removed = rows
                .iter()
                .filter(|row| {
                    active
                        .as_ref()
                        .is_some_and(|active| row.sk.starts_with(active))
                })
                .count() as u64;
            let mut next = current.value.clone();
            next.failed_count = next.failed_count.saturating_sub(removed);
            let header = self.set_write(&next, Some(&current))?;
            let after = typed::after_put(next, &header, Some(current.version));
            let mut writes = vec![header];
            writes.extend(
                rows.into_iter()
                    .map(|row| Write::delete(row.pk, row.sk, Cond::Version(row.version))),
            );
            self.db.write(writes).await?;
            current = after;
        }
    }

    /// Finishes the operation and applies the set's deadline to its outcome rows.
    pub async fn finish_set(
        &self,
        set: &SnapshotSet,
        current: &Versioned<SnapshotSet>,
    ) -> Result<Versioned<SnapshotSet>, StateError> {
        if let Some(run) = set.failure_run
            && let Some(expires) = Self::set_expiry(set)
        {
            self.change_failure_rows(current, &format!("{}/{run}/", set.id), Some(expires))
                .await?;
        }
        self.save_set(set, current).await
    }

    async fn change_failure_rows(
        &self,
        current: &Versioned<SnapshotSet>,
        prefix: &str,
        expires: Option<i64>,
    ) -> Result<(), StateError> {
        let pk = keys::set_failures(current.value.scope);
        let limit = crate::MAX_WRITES - 1;
        let mut cursor = None;
        loop {
            let rows = self.db.query(&pk, prefix, limit, cursor.as_deref()).await?;
            if rows.is_empty() {
                return Ok(());
            }
            cursor = rows.last().map(|i| i.sk.clone());
            let mut writes = vec![Self::set_guard(current)];
            writes.extend(rows.into_iter().map(|item| {
                let cond = Cond::Version(item.version);
                match expires {
                    Some(expires) => Write::put(item.expiring(Some(expires)), cond),
                    None => Write::delete(item.pk, item.sk, cond),
                }
            }));
            self.db.write(writes).await?;
        }
    }

    /// Removes the set after its keeper entries have been removed.
    pub async fn remove_set(&self, set: &Versioned<SnapshotSet>) -> Result<(), StateError> {
        self.change_failure_rows(set, &format!("{}/", set.value.id), None)
            .await?;
        self.db
            .write(vec![Write::delete(
                keys::snapshot_sets(set.value.scope),
                set.value.id.to_string(),
                set.cond(),
            )])
            .await
    }

    /// Fences per-store keeper changes against a stale set operation.
    pub fn set_guard(set: &Versioned<SnapshotSet>) -> Write {
        Write::check(
            keys::snapshot_sets(set.value.scope),
            set.value.id.to_string(),
            set.cond(),
        )
    }

    /// A restore job of this scope.
    pub async fn restore(
        &self,
        scope: SnapshotScope,
        id: Uuid,
    ) -> Result<Option<Versioned<ScopeRestore>>, StateError> {
        typed::read(
            &*self.db,
            None,
            &keys::scope_restores(scope),
            &id.to_string(),
        )
        .await
    }

    /// The scope's live restore jobs. Callers filter and order by time.
    pub async fn restores(
        &self,
        scope: SnapshotScope,
    ) -> Result<Vec<Versioned<ScopeRestore>>, StateError> {
        typed::read_all(&*self.db, &keys::scope_restores(scope), "")
            .await?
            .into_iter()
            .filter(|item| !item.sk.starts_with("worker/"))
            .map(decode_plain)
            .collect()
    }

    fn job_write(
        job: &ScopeRestore,
        previous: Option<&Versioned<ScopeRestore>>,
    ) -> Result<Write, StateError> {
        let expires = if job.execution.is_some() {
            job.heartbeat_ms.saturating_add(30 * MILLIS_PER_DAY)
        } else if job.dry_run {
            job.at_ms.saturating_add(HOUR_MS)
        } else {
            job.finished_ms
                .unwrap_or(job.at_ms)
                .saturating_add(30 * MILLIS_PER_DAY)
        };
        typed::put(
            None,
            keys::scope_restores(job.scope),
            job.id.to_string(),
            job,
            previous,
            cond_of(previous),
            Some(expires),
        )
    }

    /// Saves a job under a version check, or starts it when absent.
    pub async fn save_restore(
        &self,
        job: &ScopeRestore,
        previous: Option<&Versioned<ScopeRestore>>,
    ) -> Result<Versioned<ScopeRestore>, StateError> {
        let w = Self::job_write(job, previous)?;
        let after = typed::after_put(job.clone(), &w, previous.map(|p| p.version));
        let mut writes = vec![w];
        let active = Self::active_worker(job);
        let old = previous.and_then(|p| Self::active_worker(&p.value));
        if active != old {
            if let Some(sk) = old {
                writes.push(Write::delete(
                    keys::scope_restores(job.scope),
                    sk,
                    Cond::Any,
                ));
            }
            if let Some(sk) = active {
                writes.push(Self::worker_start(job.scope, sk, after.expires_ms));
            }
        }
        self.db.write(writes).await?;
        Ok(after)
    }

    /// Retains an immutable source plan for a confirmed run or undo. Each page is fenced
    /// against the source changing while its rows are copied to the longer lifetime.
    pub async fn retain_restore_picks(
        &self,
        source: &Versioned<ScopeRestore>,
        now_ms: i64,
    ) -> Result<Versioned<ScopeRestore>, StateError> {
        let mut cursor = None;
        let part = keys::restore_picks(source.value.id);
        let limit = crate::MAX_WRITES - 1;
        let expires = now_ms.saturating_add(30 * MILLIS_PER_DAY);
        // Retain the source first so account erasure can find its results even if
        // preparation stops before the follow-up is linked.
        let source = if source.expires_ms.is_some_and(|current| current < expires) {
            let Write::Put { item, cond } = Self::job_write(&source.value, Some(source))? else {
                return Err(StateError::Internal);
            };
            let header = Write::put(item.expiring(Some(expires)), cond);
            let after = typed::after_put(source.value.clone(), &header, Some(source.version));
            self.db.write(vec![header]).await?;
            after
        } else {
            source.clone()
        };
        let mut retained = 0u64;
        loop {
            let rows = self.db.query(&part, "", limit, cursor.as_deref()).await?;
            let n = rows.len();
            if n == 0 {
                break;
            }
            retained += n as u64;
            cursor = rows.last().map(|item| item.sk.clone());
            let mut writes = vec![Write::check(
                keys::scope_restores(source.value.scope),
                source.value.id.to_string(),
                source.cond(),
            )];
            writes.extend(
                rows.into_iter()
                    .filter(|item| item.expires_ms.is_some_and(|deadline| deadline < expires))
                    .map(|item| {
                        let cond = Cond::Version(item.version);
                        Write::put(item.expiring(Some(expires)), cond)
                    }),
            );
            if writes.len() > 1 {
                self.db.write(writes).await?;
            }
            if n < limit {
                break;
            }
        }
        if source.value.dry_run && retained != source.value.totals.stores {
            return Err(StateError::NotFound);
        }
        Ok(source)
    }

    /// Creates one follow-up and links it to its source in the same write.
    pub async fn start_followup(
        &self,
        source: &Versioned<ScopeRestore>,
        run: &ScopeRestore,
    ) -> Result<Versioned<ScopeRestore>, StateError> {
        let mut confirmed = source.value.clone();
        confirmed.execution = Some(run.id);
        confirmed.heartbeat_ms = run.at_ms;
        let w = Self::job_write(run, None)?;
        let after = typed::after_put(run.clone(), &w, None);
        let mut writes = vec![Self::job_write(&confirmed, Some(source))?, w];
        if let Some(sk) = Self::active_worker(run) {
            writes.push(Self::worker_start(run.scope, sk, after.expires_ms));
        }
        self.db.write(writes).await?;
        Ok(after)
    }

    fn active_worker(job: &ScopeRestore) -> Option<String> {
        (!job.dry_run && job.state == JobState::Running)
            .then(|| format!("worker/{}/{}", job.id, job.worker))
    }

    fn worker_start(scope: SnapshotScope, sk: String, expires_ms: Option<i64>) -> Write {
        Write::put(
            Item::new(keys::scope_restores(scope), sk, serde_json::Value::Null)
                .expiring(expires_ms),
            Cond::Absent,
        )
    }

    /// Fences a mutation against a worker that lost the job or already finished.
    pub async fn restore_guard(&self, job: &ScopeRestore) -> Result<Write, StateError> {
        // The worker item changes only when a distinct worker starts or stops, in the
        // same transaction as the job header. Progress and heartbeats touch the header
        // alone. An already-running legacy job installs a fence when a retry takes over.
        let pk = keys::scope_restores(job.scope);
        let sk = Self::active_worker(job).ok_or(StateError::Conflict)?;
        let item = self.db.get(&pk, &sk).await?.ok_or(StateError::Conflict)?;
        Ok(Write::check(pk, sk, Cond::Version(item.version)))
    }

    /// A single store's pick in this job.
    pub async fn pick(&self, job: Uuid, store: StoreId) -> Result<Option<ScopePick>, StateError> {
        let read: Option<Versioned<ScopePick>> = typed::read(
            &*self.db,
            None,
            &keys::restore_picks(job),
            &store.to_string(),
        )
        .await?;
        Ok(read.map(|p| p.value))
    }

    /// A store's result, optionally written as part of its restore request.
    pub fn pick_write(
        job: Uuid,
        pick: &ScopePick,
        expires_ms: Option<i64>,
    ) -> Result<Write, StateError> {
        typed::put(
            None,
            keys::restore_picks(job),
            pick.store.to_string(),
            pick,
            None,
            Cond::Any,
            expires_ms,
        )
    }

    /// A page of a job's store results in store ID order.
    pub async fn picks(
        &self,
        job: Uuid,
        after: Option<StoreId>,
        limit: usize,
    ) -> Result<Vec<ScopePick>, StateError> {
        let cursor = after.map(|a| a.to_string());
        self.db
            .query(&keys::restore_picks(job), "", limit, cursor.as_deref())
            .await?
            .into_iter()
            .map(|i| decode_plain(i).map(|p: Versioned<ScopePick>| p.value))
            .collect()
    }

    /// Writes the results of one batch and the matching heartbeat as one transaction.
    pub async fn save_batch(
        &self,
        job: &ScopeRestore,
        previous: &Versioned<ScopeRestore>,
        picks: &[ScopePick],
    ) -> Result<Versioned<ScopeRestore>, StateError> {
        if job.state != previous.value.state
            || job.worker != previous.value.worker
            || job.dry_run != previous.value.dry_run
        {
            return Err(StateError::Conflict);
        }
        let header = Self::job_write(job, Some(previous))?;
        let after = typed::after_put(job.clone(), &header, Some(previous.version));
        let mut writes = vec![header];
        for pick in picks {
            writes.push(Self::pick_write(job.id, pick, after.expires_ms)?);
        }
        self.db.write(writes).await?;
        Ok(after)
    }

    /// Finishes a job and gives all its result rows the same expiry as the job itself.
    pub async fn finish_restore(
        &self,
        job: &ScopeRestore,
        previous: &Versioned<ScopeRestore>,
    ) -> Result<Versioned<ScopeRestore>, StateError> {
        let finished = job.finished_ms.ok_or(StateError::Invalid(
            "a finished restore needs its finish time",
        ))?;
        if !job.dry_run {
            let mut after = None;
            let part = keys::restore_picks(job.id);
            let limit = crate::MAX_WRITES - 1;
            loop {
                let rows = self.db.query(&part, "", limit, after.as_deref()).await?;
                let n = rows.len();
                after = rows.last().map(|r| r.sk.clone());
                if n != 0 {
                    let mut writes = vec![Write::check(
                        keys::scope_restores(job.scope),
                        job.id.to_string(),
                        previous.cond(),
                    )];
                    writes.extend(rows.into_iter().map(|item| {
                        let cond = Cond::Version(item.version);
                        Write::put(
                            item.expiring(Some(finished.saturating_add(30 * MILLIS_PER_DAY))),
                            cond,
                        )
                    }));
                    self.db.write(writes).await?;
                }
                if n < limit {
                    break;
                }
            }
        }
        self.save_restore(job, Some(previous)).await
    }
}

fn store_id(id: &str) -> Result<StoreId, StateError> {
    id.parse()
        .map(StoreId::from_uuid)
        .map_err(|_| StateError::Corrupt("a store ID"))
}

/// Erases a user scope's sets, jobs and per-store results without opening field-sealed data.
pub(crate) async fn erase_user_scope(db: &dyn StateDb, user: UserId) -> Result<(), StateError> {
    async fn clear(db: &dyn StateDb, part: &str) -> Result<(), StateError> {
        for items in typed::read_all(db, part, "")
            .await?
            .chunks(crate::MAX_WRITES)
        {
            db.write(
                items
                    .iter()
                    .map(|i| Write::delete(&i.pk, &i.sk, Cond::Any))
                    .collect(),
            )
            .await?;
        }
        Ok(())
    }
    let jobs = keys::scope_restores(user);
    for item in typed::read_all(db, &jobs, "").await? {
        if item.sk.starts_with("worker/") {
            continue;
        }
        let version = item.version;
        let sk = item.sk.clone();
        let job: Versioned<ScopeRestore> = decode_plain(item)?;
        clear(db, &keys::restore_picks(&sk)).await?;
        let mut writes = vec![Write::delete(&jobs, sk, Cond::Version(version))];
        if let Some(worker) = SnapshotScopes::active_worker(&job.value) {
            writes.push(Write::delete(&jobs, worker, Cond::Any));
        }
        db.write(writes).await?;
    }
    clear(db, &keys::set_failures(user)).await?;
    clear(db, &keys::snapshot_sets(user)).await
}
