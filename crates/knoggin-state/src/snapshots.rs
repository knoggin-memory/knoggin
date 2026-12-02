// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot sets and scope restore jobs. A store's mark, rather than the set, holds
//! membership. Restore picks have their own items so a server job can page them.

use std::{fmt, sync::Arc};

use knoggin_core::{Sensitive, StoreId, UserId, snapshot::HOUR_MS, time::MILLIS_PER_DAY};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::record::{Actor, Newest, Record, Versioned, cond_of, decode, decode_plain};
use crate::{Cond, FieldKeys, StateDb, StateError, Write, keys, typed};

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
    /// Store IDs whose operation failed.
    pub failed: Vec<StoreId>,
    /// Number of failed stores, including ones beyond the returned sample.
    pub failed_count: u64,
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
    /// The first execution of this preview, also used for safe retries.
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

    fn set_write(
        &self,
        set: &SnapshotSet,
        previous: Option<&Versioned<SnapshotSet>>,
    ) -> Result<Write, StateError> {
        // A stale creation remains visible long enough to inspect or remove. Edits retain
        // the record until retried, even if the original retention date has passed.
        let expires = match set.state {
            SetState::Running if !set.kept => {
                Some(set.until_ms.max(set.at_ms.saturating_add(HOUR_MS)))
            }
            SetState::Done if !set.kept => Some(set.until_ms),
            _ => None,
        };
        typed::put(
            Some(&self.fields),
            keys::snapshot_sets(set.scope),
            set.id.to_string(),
            set,
            previous,
            cond_of(previous),
            expires,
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

    /// Removes the set after its keeper entries have been removed.
    pub async fn remove_set(&self, set: &Versioned<SnapshotSet>) -> Result<(), StateError> {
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
            .map(decode_plain)
            .collect()
    }

    fn job_write(
        job: &ScopeRestore,
        previous: Option<&Versioned<ScopeRestore>>,
    ) -> Result<Write, StateError> {
        let expires = if job.dry_run {
            job.at_ms.saturating_add(HOUR_MS)
        } else {
            job.finished_ms
                .unwrap_or(job.heartbeat_ms)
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
        self.db.write(vec![w]).await?;
        Ok(after)
    }

    /// Creates one execution and associates it with the preview in the same write.
    pub async fn start_restore(
        &self,
        preview: &Versioned<ScopeRestore>,
        run: &ScopeRestore,
    ) -> Result<Versioned<ScopeRestore>, StateError> {
        let mut confirmed = preview.value.clone();
        confirmed.execution = Some(run.id);
        let w = Self::job_write(run, None)?;
        let after = typed::after_put(run.clone(), &w, None);
        self.db
            .write(vec![Self::job_write(&confirmed, Some(preview))?, w])
            .await?;
        Ok(after)
    }

    /// Fences a mutation against a worker that lost the job or already finished.
    pub async fn restore_guard(&self, job: &ScopeRestore) -> Result<Write, StateError> {
        let read = self
            .restore(job.scope, job.id)
            .await?
            .filter(|r| r.value.worker == job.worker && r.value.state == JobState::Running)
            .ok_or(StateError::Conflict)?;
        Ok(Write::check(
            keys::scope_restores(job.scope),
            job.id.to_string(),
            read.cond(),
        ))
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
    for job in typed::read_all(db, &jobs, "").await? {
        clear(db, &keys::restore_picks(&job.sk)).await?;
    }
    clear(db, &jobs).await?;
    clear(db, &keys::snapshot_sets(user)).await
}
