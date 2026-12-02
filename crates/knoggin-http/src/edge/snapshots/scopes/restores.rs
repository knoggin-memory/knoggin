// SPDX-License-Identifier: AGPL-3.0-only
use knoggin_state::snapshots::{ScopeTotals, SetState, SnapshotSet};
use tokio::task::JoinSet;

use super::*;

const HEARTBEAT_MS: i64 = 10_000;
const INTERRUPTED_MS: i64 = 60_000;

#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ScopeRestoreRequest {
    #[ts(optional)]
    set: Option<Uuid>,
    #[ts(optional)]
    at: Option<Timestamp>,
    #[ts(optional)]
    dry_run: Option<bool>,
    #[ts(optional)]
    preview: Option<Uuid>,
    #[ts(optional)]
    undo_forgets: Option<bool>,
}

#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScopeRestoreTarget {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    set: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    at: Option<Timestamp>,
}

#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScopeRestoreTotals {
    stores: u64,
    restored: u64,
    waiting: u64,
    ready: u64,
    unchanged: u64,
    skipped: u64,
    skipped_by_reason: BTreeMap<String, u64>,
    failed: u64,
}

#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScopeRestoreStore {
    store_id: StoreId,
    name: String,
    snapshot: Option<RestorePick>,
    state: &'static str,
    reason: Option<String>,
    brings_back_forgotten: bool,
}

#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = ScopeRestore)]
#[ts(rename = "ScopeRestore")]
pub(crate) struct JobView {
    id: Uuid,
    scope: SnapshotScopeView,
    target: ScopeRestoreTarget,
    dry_run: bool,
    /// `running`, `done`, `failed` or `interrupted`.
    state: &'static str,
    reason: Option<&'static str>,
    requested_by: WhoView,
    requested_at: Timestamp,
    finished_at: Option<Timestamp>,
    undoes: Option<Uuid>,
    preview: Option<Uuid>,
    brings_back_forgotten: bool,
    totals: ScopeRestoreTotals,
    stores: Vec<ScopeRestoreStore>,
    next_cursor: Option<StoreId>,
}

pub(super) fn view(
    edge: &EdgeState,
    access: &ScopeAccess,
    job: &ScopeRestore,
    stores: Vec<ScopeRestoreStore>,
    next_cursor: Option<StoreId>,
) -> JobView {
    let totals = &job.totals;
    JobView {
        id: job.id,
        scope: job.scope.into(),
        target: match job.target {
            ScopeTarget::At(at) => ScopeRestoreTarget {
                at: Some(Timestamp::from_millis(at)),
                set: None,
            },
            ScopeTarget::Set(set) => ScopeRestoreTarget {
                at: None,
                set: Some(set),
            },
        },
        dry_run: job.dry_run,
        state: match job.state {
            JobState::Running if interrupted(job, edge.now()) => "interrupted",
            JobState::Running => "running",
            JobState::Done => "done",
            JobState::Failed => "failed",
        },
        reason: (job.state == JobState::Failed).then_some("job_failed"),
        requested_by: sets::who(edge, access, job.by),
        requested_at: Timestamp::from_millis(job.at_ms),
        finished_at: job.finished_ms.map(Timestamp::from_millis),
        undoes: job.undoes,
        preview: job.preview,
        brings_back_forgotten: job.undo_forgets,
        totals: ScopeRestoreTotals {
            stores: totals.stores,
            restored: totals.restored,
            waiting: totals.waiting,
            ready: totals.ready,
            unchanged: totals.unchanged,
            skipped: totals.skipped.values().sum(),
            skipped_by_reason: totals.skipped.clone(),
            failed: totals.failed,
        },
        stores,
        next_cursor,
    }
}

async fn load(
    edge: &EdgeState,
    access: &ScopeAccess,
    id: Uuid,
) -> Result<Versioned<ScopeRestore>, ApiError> {
    db(edge)
        .restore(access.scope, id)
        .await
        .map_err(state_error)?
        .filter(|job| {
            !job.value.dry_run
                || job.value.execution.is_some()
                || edge.now().saturating_sub(job.value.at_ms) < HOUR_MS
        })
        .ok_or_else(|| ApiError::not_found("No such restore"))
}

fn interrupted(job: &ScopeRestore, now: i64) -> bool {
    job.state == JobState::Running && now.saturating_sub(job.heartbeat_ms) >= INTERRUPTED_MS
}

fn make_job(
    edge: &EdgeState,
    access: &ScopeAccess,
    target: ScopeTarget,
    undo_forgets: bool,
    dry_run: bool,
) -> ScopeRestore {
    let now = edge.now();
    ScopeRestore {
        id: Uuid::now_v7(),
        scope: access.scope,
        target,
        at_ms: now,
        by: access.actor(edge),
        dry_run,
        undo_forgets,
        preview: None,
        undoes: None,
        execution: None,
        worker: Uuid::now_v7(),
        heartbeat_ms: now,
        state: JobState::Running,
        finished_ms: None,
        totals: ScopeTotals::default(),
    }
}

pub(super) async fn request(
    edge: EdgeState,
    access: ScopeAccess,
    body: ScopeRestoreRequest,
) -> Answer {
    owner_only(&edge, &access.caller)?;
    edge.place()?;
    let target = match (body.set, body.at) {
        (Some(id), None) => ScopeTarget::Set(id),
        (None, Some(at)) => ScopeTarget::At(at.millis()),
        _ => return Err(ApiError::invalid_argument("set", "send either set or at")),
    };
    let dry_run = body.dry_run.unwrap_or_default();
    let undo_forgets = body.undo_forgets.unwrap_or_default();
    let db = db(&edge);
    let mut job = make_job(&edge, &access, target, undo_forgets, dry_run);

    if dry_run {
        if body.preview.is_some() {
            return Err(ApiError::invalid_argument(
                "preview",
                "a preview cannot confirm another preview",
            ));
        }
        if let ScopeTarget::Set(id) = target {
            let set = db
                .set(access.scope, id)
                .await
                .map_err(state_error)?
                .ok_or_else(|| ApiError::not_found("No such snapshot set"))?;
            if set.value.state != knoggin_state::snapshots::SetState::Done {
                return Err(conflict("The snapshot set is still changing."));
            }
        }
        access.check_target(&edge).await?;
        let current = db.save_restore(&job, None).await.map_err(state_error)?;
        if access.scope != SnapshotScope::Server {
            let done = run(&edge, &access, current, Work::Preview).await?;
            let mut picks = Vec::new();
            loop {
                let page = db
                    .picks(
                        done.value.id,
                        picks.last().map(|p: &ScopePick| p.store),
                        PAGE,
                    )
                    .await
                    .map_err(state_error)?;
                let n = page.len();
                picks.extend(page);
                if n < PAGE {
                    break;
                }
            }
            let stores = rows(&edge, &access, picks).await;
            return json(
                StatusCode::OK,
                &view(&edge, &access, &done.value, stores, None),
            );
        }
        start(&edge, &access, current, Work::Preview);
        return json(
            StatusCode::ACCEPTED,
            &view(&edge, &access, &job, Vec::new(), None),
        );
    }

    let id = body
        .preview
        .ok_or_else(|| ApiError::invalid_argument("preview", "preview the restore first"))?;
    access.check_target(&edge).await?;
    job.preview = Some(id);
    followup(edge, access, id, job, Work::Execute(id)).await
}

pub(super) async fn undo(edge: EdgeState, access: ScopeAccess, id: Uuid) -> Answer {
    owner_only(&edge, &access.caller)?;
    edge.place()?;
    let original = load(&edge, &access, id).await?;
    if original.value.dry_run || original.value.state != JobState::Done {
        return Err(conflict("This restore cannot be undone yet."));
    }
    let mut job = make_job(&edge, &access, original.value.target, false, false);
    job.undoes = Some(id);
    followup(edge, access, id, job, Work::Undo(id)).await
}

async fn followup(
    edge: EdgeState,
    access: ScopeAccess,
    id: Uuid,
    job: ScopeRestore,
    work: Work,
) -> Answer {
    let db = db(&edge);
    let invalid_preview =
        || ApiError::invalid_argument("preview", "use a completed preview for this restore");
    for _ in 0..5 {
        let source = load(&edge, &access, id).await?;
        if job.preview.is_some()
            && (!source.value.dry_run
                || source.value.state != JobState::Done
                || source.value.target != job.target
                || source.value.undo_forgets != job.undo_forgets
                || source.value.by != job.by)
        {
            return Err(invalid_preview());
        }
        let attempt = if let Some(previous) = source.value.execution {
            let old = load(&edge, &access, previous).await?;
            if old.value.by != job.by {
                return Err(ApiError::permission_denied(
                    "This restore was started by someone else.",
                ));
            }
            if !interrupted(&old.value, edge.now()) && old.value.state != JobState::Failed {
                return json(
                    StatusCode::ACCEPTED,
                    &view(&edge, &access, &old.value, Vec::new(), None),
                );
            }
            if job.preview.is_some() {
                // Older writers left a linked preview on its original one-hour expiry.
                // A retry of that same execution can retain the plan while it still exists.
                // The original execution time also keeps a durable plan on its usual deadline.
                match db.retain_restore_picks(&source, old.value.at_ms).await {
                    Ok(_) => {}
                    Err(StateError::Conflict) => continue,
                    Err(e) => return Err(state_error(e)),
                }
            }
            let mut next = old.value.clone();
            next.state = JobState::Running;
            next.finished_ms = None;
            next.heartbeat_ms = edge.now();
            next.worker = Uuid::now_v7();
            db.save_restore(&next, Some(&old)).await
        } else {
            if job.preview.is_some() && edge.now().saturating_sub(source.value.at_ms) >= HOUR_MS {
                return Err(invalid_preview());
            }
            let source = match db.retain_restore_picks(&source, job.at_ms).await {
                Ok(source) => source,
                Err(StateError::Conflict) => continue,
                Err(e) => return Err(state_error(e)),
            };
            if job.preview.is_some() && edge.now().saturating_sub(source.value.at_ms) >= HOUR_MS {
                return Err(invalid_preview());
            }
            db.start_followup(&source, &job).await
        };
        match attempt {
            Ok(current) => {
                let reply = view(&edge, &access, &current.value, Vec::new(), None);
                start(&edge, &access, current, work);
                return json(StatusCode::ACCEPTED, &reply);
            }
            Err(StateError::Conflict) => continue,
            Err(e) => return Err(state_error(e)),
        }
    }
    Err(ApiError::unavailable(2))
}

pub(super) async fn get_job(
    edge: EdgeState,
    access: ScopeAccess,
    id: Uuid,
    cursor: Option<String>,
) -> Answer {
    edge.place()?;
    let mut job = load(&edge, &access, id).await?.value;
    if job.dry_run && job.by != access.actor(&edge) {
        return Err(ApiError::not_found("No such restore"));
    }
    let cursor = cursor
        .as_deref()
        .map(|s| parse_id("cursor", s).map(StoreId::from_uuid))
        .transpose()?;
    let db = db(&edge);
    let mut picks = db.picks(id, cursor, PAGE + 1).await.map_err(state_error)?;
    let next = if picks.len() > PAGE {
        picks.truncate(PAGE);
        picks.last().map(|p| p.store)
    } else {
        None
    };
    if job.totals.waiting > 0 {
        job.totals = live_totals(&edge, id).await?;
        for p in &mut picks {
            refresh_pick(&edge, p).await;
        }
    }
    let stores = rows(&edge, &access, picks).await;
    json(StatusCode::OK, &view(&edge, &access, &job, stores, next))
}

async fn rows(
    edge: &EdgeState,
    access: &ScopeAccess,
    picks: Vec<ScopePick>,
) -> Vec<ScopeRestoreStore> {
    stream::iter(picks)
        .map(|p| async move {
            let name = access.store_name(edge, p.store).await;
            ScopeRestoreStore {
                store_id: p.store,
                name,
                snapshot: p.point.and_then(Newest::name).map(|n| RestorePick {
                    id: n.to_string(),
                    taken_at: p.taken_ms.map(Timestamp::from_millis),
                }),
                state: match p.state {
                    PickState::Ready => "ready",
                    PickState::Unchanged => "unchanged",
                    PickState::Skipped => "skipped",
                    PickState::Waiting => "waiting",
                    PickState::Done => "done",
                    PickState::Cancelled => "cancelled",
                    PickState::Failed => "failed",
                },
                reason: p.reason,
                brings_back_forgotten: p.forgotten,
            }
        })
        .buffered(BATCH)
        .collect()
        .await
}

async fn live_totals(edge: &EdgeState, job: Uuid) -> Result<ScopeTotals, ApiError> {
    let db = db(edge);
    let mut after = None;
    let mut totals = ScopeTotals::default();
    loop {
        let picks = db.picks(job, after, PAGE).await.map_err(state_error)?;
        let n = picks.len();
        after = picks.last().map(|p| p.store);
        let mut pending = stream::iter(picks)
            .map(|mut p| async move {
                refresh_pick(edge, &mut p).await;
                p
            })
            .buffer_unordered(BATCH);
        while let Some(p) = pending.next().await {
            totals.add(&p);
        }
        if n < PAGE {
            return Ok(totals);
        }
    }
}

async fn refresh_pick(edge: &EdgeState, p: &mut ScopePick) {
    if p.state != PickState::Waiting {
        return;
    }
    match edge.inner().stores.get(p.store).await {
        Ok(Some(record)) => match record.value.last_restore {
            Some(last) if Some(last.id) == p.restore => {
                p.state = match last.state {
                    RestoreState::Done | RestoreState::Undone => PickState::Done,
                    RestoreState::Cancelled => PickState::Cancelled,
                    RestoreState::Failed | RestoreState::Expired => PickState::Failed,
                    RestoreState::Waiting | RestoreState::Running => PickState::Waiting,
                };
                p.reason = last.reason;
            }
            _ => {
                p.state = PickState::Skipped;
                p.reason = Some("restored_again".into());
            }
        },
        Ok(None) => {
            p.state = PickState::Skipped;
            p.reason = Some("deleted".into());
        }
        Err(_) => {}
    }
}

#[derive(Clone, Copy)]
enum Work {
    Preview,
    Execute(Uuid),
    Undo(Uuid),
}

fn start(edge: &EdgeState, access: &ScopeAccess, current: Versioned<ScopeRestore>, work: Work) {
    let (edge, access) = (edge.clone(), access.clone());
    tokio::spawn(async move {
        let id = current.value.id;
        if let Err(e) = run(&edge, &access, current, work).await {
            tracing::warn!(restore_id = %id, error = ?e, "a scope restore job stopped");
            // The last heartbeat makes this run visible as interrupted, with its
            // committed store results intact for an explicit retry.
        }
    });
}

async fn run(
    edge: &EdgeState,
    access: &ScopeAccess,
    mut current: Versioned<ScopeRestore>,
    work: Work,
) -> Result<Versioned<ScopeRestore>, ApiError> {
    let db = db(edge);
    let place = edge.place()?;
    let job = current.value.clone();
    let mut totals = ScopeTotals::default();
    let mut heartbeat = tokio::time::interval(Duration::from_millis(HEARTBEAT_MS as u64));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let enumeration = store_ids(edge, access, &db, &work);
    tokio::pin!(enumeration);
    let ids = loop {
        tokio::select! {
            ids = &mut enumeration => break ids?,
            _ = heartbeat.tick() => {
                // Keep the worker current even while it reads a large server scope.
                let counts = current.value.totals.clone();
                current = update(&db, edge, &current, &counts, &[]).await?;
            }
        }
    };
    for batch in ids.chunks(BATCH) {
        // A child can hold the local state database lock while its write reaches disk.
        // Let it finish independently if a heartbeat is waiting for that same lock.
        let mut results = JoinSet::new();
        for &id in batch {
            let (edge, access, place, db, job) = (
                edge.clone(),
                access.clone(),
                place.clone(),
                db.clone(),
                job.clone(),
            );
            results.spawn(async move {
                let task = ScopedStore {
                    edge: &edge,
                    access: &access,
                    place: place.as_ref(),
                    db: &db,
                    job: &job,
                    id,
                };
                task.process(&work).await
            });
        }
        let mut picks = Vec::new();
        loop {
            tokio::select! {
                p = results.join_next() => match p {
                    Some(p) => {
                        let p = p.map_err(|e| ApiError::from_join(&e))??;
                        totals.add(&p);
                        picks.push(p);
                    }
                    None => break,
                },
                _ = heartbeat.tick() => {
                    current = update(&db, edge, &current, &totals, &picks).await?;
                    picks.clear();
                }
            }
        }
        current = update(&db, edge, &current, &totals, &picks).await?;
    }
    let mut done = current.value.clone();
    done.heartbeat_ms = edge.now();
    done.totals = totals;
    done.finished_ms = Some(done.heartbeat_ms);
    done.state = JobState::Done;
    db.finish_restore(&done, &current)
        .await
        .map_err(state_error)
}

async fn store_ids(
    edge: &EdgeState,
    access: &ScopeAccess,
    db: &SnapshotScopes,
    work: &Work,
) -> Result<Vec<StoreId>, ApiError> {
    let mut ids = match work {
        Work::Preview => access.stores(edge).await?,
        Work::Execute(_) | Work::Undo(_) => Vec::new(),
    };
    if let Work::Execute(preview) | Work::Undo(preview) = work {
        // A store that left the scope also gets an outcome. An undo visits only stores
        // for which the original run recorded results.
        let mut after = None;
        loop {
            let picks = db.picks(*preview, after, PAGE).await.map_err(state_error)?;
            let n = picks.len();
            after = picks.last().map(|p| p.store);
            ids.extend(
                picks
                    .into_iter()
                    .filter(|p| !matches!(work, Work::Undo(_)) || p.restore.is_some())
                    .map(|p| p.store),
            );
            if n < PAGE {
                break;
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

async fn update(
    db: &SnapshotScopes,
    edge: &EdgeState,
    current: &Versioned<ScopeRestore>,
    totals: &ScopeTotals,
    picks: &[ScopePick],
) -> Result<Versioned<ScopeRestore>, ApiError> {
    let mut next = current.value.clone();
    next.heartbeat_ms = edge.now();
    next.totals = totals.clone();
    db.save_batch(&next, current, picks)
        .await
        .map_err(state_error)
}

fn skipped(store: StoreId, reason: &str) -> ScopePick {
    ScopePick {
        store,
        point: None,
        taken_ms: None,
        forgotten: false,
        state: PickState::Skipped,
        reason: Some(reason.into()),
        restore: None,
        keeper: None,
    }
}

fn error_pick(store: StoreId, e: ApiError) -> ScopePick {
    let reason = e.reason.unwrap_or_else(|| e.code.as_str());
    let mut pick = skipped(store, reason);
    if !matches!(e.code, Code::PermissionDenied | Code::NotFound)
        && !matches!(
            e.reason,
            Some(
                "deleted"
                    | "shared"
                    | "restore_in_progress"
                    | "restored_again"
                    | "would_undo_forget"
                    | "changed_since_preview"
            )
        )
    {
        pick.state = PickState::Failed;
    }
    pick
}

/// Scope selection rules shared by the router, daemon and direct operator commands.
#[derive(Debug, Clone, Copy)]
pub struct ScopeSelection {
    /// Store membership boundary.
    pub scope: SnapshotScope,
    /// Snapshot set or time to restore.
    pub target: ScopeTarget,
    /// Whether the person confirmed undoing forgets.
    pub undo_forgets: bool,
    /// Retention configuration when reading the listing.
    pub retention_days: u32,
    /// Time at which to check purges and timed keepers.
    pub now_ms: i64,
}

impl ScopeSelection {
    /// Decide using only the supplied listing, record and live-store observation. Preview
    /// and execution run this same plan and execution compares the result before writing.
    pub fn pick(&self, record: &StoreRecord, files: &[SnapshotObject], unsaved: bool) -> ScopePick {
        let now = self.now_ms;
        let id = record.id;
        if record.deleted_at_ms.is_some() {
            return skipped(id, "deleted");
        }
        if let SnapshotScope::User(user) = self.scope {
            if record.user_id != user {
                return skipped(id, "permission_denied");
            }
            if record.shared {
                return skipped(id, "shared");
            }
        }
        if record.restore.is_some() {
            return skipped(id, "restore_in_progress");
        }

        let mut keeper = None;
        let name = match self.target {
            ScopeTarget::At(ms) => match pick_at(
                record,
                files,
                Timestamp::from_millis(ms),
                self.retention_days,
                now,
            ) {
                Ok(name) => name,
                Err(_) => return skipped(id, "no_snapshot_before"),
            },
            ScopeTarget::Set(set) => {
                let floor = record.floor_at(now).and_then(Newest::name);
                let Some((name, held_by)) = record.marks.iter().find_map(|m| {
                    let held_by = live(m, now).find(|k| k.by == KeeperId::Set(set))?;
                    let name = m.name.name()?;
                    (floor.is_none_or(|f| name >= f)
                        && !record.snapshot_removed(m.name, now)
                        && complete_restore_point(record, &restore_files(files), name, now))
                    .then_some((name, *held_by))
                }) else {
                    return skipped(id, "not_in_set");
                };
                keeper = Some(held_by);
                name
            }
        };
        let point = Newest::from(name);
        let taken_ms = files
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.last_modified.millis());
        let forgotten = record.holds_forgotten(point);
        let (state, reason) = if forgotten && !self.undo_forgets {
            (PickState::Skipped, Some("would_undo_forget".into()))
        } else if record.newest == Some(point) && !unsaved {
            (PickState::Unchanged, None)
        } else {
            (PickState::Ready, None)
        };
        ScopePick {
            store: id,
            point: Some(point),
            taken_ms,
            forgotten,
            state,
            reason,
            restore: None,
            keeper,
        }
    }
}

struct ScopedStore<'a> {
    edge: &'a EdgeState,
    access: &'a ScopeAccess,
    place: &'a dyn SnapshotPlace,
    db: &'a SnapshotScopes,
    job: &'a ScopeRestore,
    id: StoreId,
}

impl ScopedStore<'_> {
    async fn process(&self, work: &Work) -> Result<ScopePick, ApiError> {
        let result = match work {
            Work::Preview => self.current_pick().await.map(|(_, p, _, _)| p),
            Work::Execute(preview) => self.execute(*preview).await,
            Work::Undo(original) => self.undo(*original).await,
        };
        match result {
            Err(e) if e.reason == Some("restore_write_unconfirmed") => Err(e),
            result => Ok(result.unwrap_or_else(|e| error_pick(self.id, e))),
        }
    }

    async fn current_pick(
        &self,
    ) -> Result<(Acting, ScopePick, bool, Vec<SnapshotObject>), ApiError> {
        for _ in 0..2 {
            let before = self.access.store(self.edge, self.id).await?.store.value;
            let unsaved = self.place.unsaved(self.id).await?;
            let files = self.place.files(self.id).await?;
            let a = self.access.store(self.edge, self.id).await?;
            if a.store.value.holder != before.holder || a.store.value.newest != before.newest {
                // A save may advance the record while the listing is flushed.
                continue;
            }
            let selection = ScopeSelection {
                scope: self.job.scope,
                target: self.job.target,
                undo_forgets: self.job.undo_forgets,
                retention_days: self.edge.inner().config.retention_days,
                now_ms: self.edge.now(),
            };
            let p = selection.pick(&a.store.value, &files, unsaved);
            return Ok((a, p, unsaved, files));
        }
        Err(ApiError::unavailable(2))
    }

    async fn execute(&self, preview: Uuid) -> Result<ScopePick, ApiError> {
        if let Some(pick) = self.resume_pick(false).await? {
            return Ok(pick);
        }
        let expected = self.db.pick(preview, self.id).await.map_err(state_error)?;
        let (a, mut pick, unsaved, files) = match self.current_pick().await {
            Ok(found) => found,
            Err(e) => {
                let p = error_pick(self.id, e);
                return Ok(
                    if expected.as_ref() == Some(&p) || p.state == PickState::Failed {
                        p
                    } else {
                        skipped(self.id, "changed_since_preview")
                    },
                );
            }
        };
        if expected.as_ref() != Some(&pick) {
            return Ok(skipped(self.id, "changed_since_preview"));
        }
        if pick.state != PickState::Ready {
            return Ok(pick);
        }
        let target = pick.point.ok_or_else(ApiError::internal)?;
        let name = target.name().ok_or_else(ApiError::internal)?;
        let paths = restore_files(&files);
        let id = Uuid::now_v7();
        let ask = RestoreAsk {
            id,
            target,
            by: a.actor,
            person: a.person,
            undo_forgets: self.job.undo_forgets,
            below_floor: false,
            undoes: None,
            scope_restore: Some(self.job.id),
        };
        let changed = || {
            conflict("The store changed since the preview.").with_reason("changed_since_preview")
        };
        let set = match self.job.target {
            ScopeTarget::Set(id) => Some(
                self.db
                    .set(self.job.scope, id)
                    .await
                    .map_err(state_error)?
                    .filter(|s| s.value.state == SetState::Done)
                    .ok_or_else(changed)?,
            ),
            ScopeTarget::At(_) => None,
        };
        pick.restore = Some(id);
        pick.state = PickState::Waiting;
        let result = self
            .write(
                &a,
                &pick,
                AppAction::RestoreStarted,
                set.as_ref(),
                |record| {
                    let now = self.edge.now();
                    let time_pick_may_move = set.is_none() && record.newest != a.store.value.newest;
                    if time_pick_may_move
                        || record.forget_epoch != a.store.value.forget_epoch
                        || record.holder != a.store.value.holder
                        || (record.newest == Some(target) && !unsaved)
                        || record.holds_forgotten(target) != pick.forgotten
                        || !complete_restore_point(record, &paths, name, now)
                    {
                        return Err(changed());
                    }
                    if set.is_some()
                        && (!record.marks.iter().any(|m| {
                            m.name == target && live(m, now).any(|k| Some(*k) == pick.keeper)
                        }) || record.snapshot_removed(target, now)
                            || record.floor_at(now).is_some_and(|floor| floor > target))
                    {
                        return Err(changed());
                    }
                    self.begin_child_restore(record, &ask, now)
                },
            )
            .await;
        if let Err(error) = result {
            if matches!(error.reason, Some("shared" | "deleted"))
                || self
                    .edge
                    .inner()
                    .stores
                    .get(self.id)
                    .await
                    .is_ok_and(|record| {
                        record.is_none_or(|record| self.access.check_record(&record.value).is_err())
                    })
            {
                return Err(changed());
            }
            if let Some(set) = &set
                && self
                    .db
                    .set(set.value.scope, set.value.id)
                    .await
                    .is_ok_and(|record| record.is_none_or(|current| current.version != set.version))
            {
                return Err(changed());
            }
            return Err(error);
        }
        self.drive(pick, false).await
    }

    async fn resume_pick(&self, eager: bool) -> Result<Option<ScopePick>, ApiError> {
        let Some(pick) = self
            .db
            .pick(self.job.id, self.id)
            .await
            .map_err(state_error)?
        else {
            return Ok(None);
        };
        match pick.state {
            PickState::Waiting => self.drive(pick, eager).await.map(Some),
            PickState::Cancelled if eager => {
                self.end_cancelled(&pick).await?;
                Ok(Some(pick))
            }
            _ => Ok(Some(pick)),
        }
    }

    async fn end_cancelled(&self, pick: &ScopePick) -> Result<(), ApiError> {
        let a = self.access.store(self.edge, self.id).await?;
        if a.store.value.last_restore.as_ref().is_some_and(|last| {
            Some(last.id) == pick.restore && last.state == RestoreState::Cancelled
        }) {
            self.place.restore_ended(self.id).await;
        }
        Ok(())
    }

    async fn undo(&self, original: Uuid) -> Result<ScopePick, ApiError> {
        if let Some(pick) = self.resume_pick(true).await? {
            return Ok(pick);
        }
        let a = self.access.store(self.edge, self.id).await?;
        let record = &a.store.value;
        let expected = self
            .db
            .pick(original, self.id)
            .await
            .map_err(state_error)?
            .and_then(|p| p.restore);
        let Some(last) = record
            .last_restore
            .as_ref()
            .filter(|l| l.scope_restore == Some(original) && Some(l.id) == expected)
        else {
            return Ok(skipped(self.id, "restored_again"));
        };
        let now = self.edge.now();
        match last.state {
            RestoreState::Waiting => {
                let mut p = skipped(self.id, "cancelled");
                p.state = PickState::Cancelled;
                p.reason = None;
                p.restore = Some(last.id);
                self.write(&a, &p, AppAction::RestoreCancelled, None, |r| {
                    if !r
                        .last_restore
                        .as_ref()
                        .is_some_and(|l| l.id == last.id && l.state == RestoreState::Waiting)
                    {
                        return Err(conflict("The store started restoring.")
                            .with_reason("restore_in_progress"));
                    }
                    r.cancel_restore(Some(now));
                    Ok(())
                })
                .await?;
                self.end_cancelled(&p).await?;
                Ok(p)
            }
            RestoreState::Done => {
                let target = last.before.ok_or_else(snapshot_gone)?;
                let name = target.name().ok_or_else(snapshot_gone)?;
                let files = self.place.files(self.id).await?;
                let Some(file) = files.iter().find(|f| f.name == name) else {
                    return Err(snapshot_gone());
                };
                let id = Uuid::now_v7();
                let p = ScopePick {
                    store: self.id,
                    point: Some(target),
                    taken_ms: Some(file.last_modified.millis()),
                    forgotten: record.holds_forgotten(target),
                    state: PickState::Waiting,
                    reason: None,
                    restore: Some(id),
                    keeper: None,
                };
                let ask = RestoreAsk {
                    id,
                    target,
                    by: a.actor,
                    person: a.person,
                    undo_forgets: false,
                    below_floor: false,
                    undoes: Some(last.id),
                    scope_restore: Some(self.job.id),
                };
                self.write(&a, &p, AppAction::RestoreUndone, None, |r| {
                    if !r
                        .last_restore
                        .as_ref()
                        .is_some_and(|l| l.id == last.id && l.state == RestoreState::Done)
                    {
                        return Err(conflict("The store has been restored again.")
                            .with_reason("restored_again"));
                    }
                    self.begin_child_restore(r, &ask, self.edge.now())
                })
                .await?;
                self.drive(p, true).await
            }
            RestoreState::Running => Ok(skipped(self.id, "restore_in_progress")),
            _ => Ok(skipped(self.id, "nothing_to_undo")),
        }
    }

    fn begin_child_restore(
        &self,
        record: &mut StoreRecord,
        ask: &RestoreAsk,
        now: i64,
    ) -> Result<(), ApiError> {
        record.begin_restore(ask, now).map_err(begin_refused)?;
        // The requesting person's identity keeps the normal restore checks, including
        // the rate limit. Only the recorded attribution uses the operator label.
        if self.job.scope == SnapshotScope::Server
            && let Some(child) = record.last_restore.as_mut()
        {
            child.by = Actor::Operator;
        }
        Ok(())
    }

    async fn write(
        &self,
        a: &Acting,
        pick: &ScopePick,
        action: AppAction,
        set: Option<&Versioned<SnapshotSet>>,
        mut apply: impl FnMut(&mut StoreRecord) -> Result<(), ApiError>,
    ) -> Result<(), ApiError> {
        let caller = self.access.caller_now(self.edge).await?;
        let auth = knoggin_state::Users::guard(&caller.user);
        let worker = self.db.restore_guard(self.job).await.map_err(state_error)?;
        let detail = serde_json::json!({ "restore": pick.restore, "scopeRestore": self.job.id });
        let written = self
            .edge
            .change_noted_with(
                &a.store.value,
                |_, _| {
                    let mut events = vec![a.event(self.edge, action, Some(detail.clone()))];
                    if pick.forgotten && self.job.undo_forgets {
                        events.push(a.event(
                            self.edge,
                            AppAction::ForgetUndone,
                            Some(detail.clone()),
                        ));
                    }
                    events
                },
                |r| {
                    self.access.check_record(r)?;
                    r.drop_expired_set_keepers(self.edge.now());
                    apply(r)?;
                    Ok(())
                },
                |_, _| {
                    let mut writes = vec![
                        auth.clone(),
                        worker.clone(),
                        SnapshotScopes::pick_write(
                            self.job.id,
                            pick,
                            Some(self.edge.now().saturating_add(30 * MILLIS_PER_DAY)),
                        )?,
                    ];
                    writes.extend(set.map(SnapshotScopes::set_guard));
                    Ok(writes)
                },
            )
            .await;
        match written {
            Ok(_) => Ok(()),
            Err(e) if matches!(e.code, Code::Unavailable | Code::Internal) => {
                // A failed reply can follow a committed transaction. Leave the job
                // resumable if we cannot confirm this exact child and its outcome.
                if self
                    .db
                    .pick(self.job.id, self.id)
                    .await
                    .is_ok_and(|stored| stored.as_ref() == Some(pick))
                {
                    Ok(())
                } else {
                    Err(e.with_reason("restore_write_unconfirmed"))
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn drive(&self, mut pick: ScopePick, eager: bool) -> Result<ScopePick, ApiError> {
        let Some(id) = pick.restore else {
            return Ok(pick);
        };
        refresh_pick(self.edge, &mut pick).await;
        if pick.state != PickState::Waiting {
            return Ok(pick);
        }

        let result = async {
            let a = self.access.store(self.edge, self.id).await?;
            if !a
                .store
                .value
                .waiting_restore()
                .is_some_and(|(current, _)| current == id)
            {
                return Ok(());
            }
            let files = self.place.files(self.id).await?;
            let record = &a.store.value;
            let now = self.edge.now();
            let floor = record.floor_at(now).and_then(Newest::name);
            let target = pick
                .point
                .and_then(Newest::name)
                .ok_or_else(snapshot_gone)?;
            if floor.is_some_and(|f| target < f)
                || !complete_restore_point(record, &restore_files(&files), target, now)
            {
                return Err(snapshot_gone());
            }
            let open = self.place.is_open(self.id).await?;
            if open {
                self.place.call(self.id, StoreVerb::Close).await?;
            }
            if open || eager || pick.forgotten {
                let _permit = self
                    .edge
                    .inner()
                    .scope_open
                    .acquire()
                    .await
                    .map_err(|_| ApiError::internal())?;
                let latest = self.access.store(self.edge, self.id).await?;
                if latest
                    .store
                    .value
                    .waiting_restore()
                    .is_some_and(|(current, _)| current == id)
                {
                    self.place.call(self.id, StoreVerb::Open).await?;
                    // Open returns once the point is loaded. Include its first save in
                    // the job so an eagerly opened store reports the committed result.
                    self.place.call(self.id, StoreVerb::Save).await?;
                }
            }
            Ok::<_, ApiError>(())
        }
        .await;
        if let Err(e) = result {
            let reason = e.reason.unwrap_or_else(|| e.code.as_str());
            let settled = self
                .edge
                .finish_change(
                    self.id,
                    |_, _| Vec::new(),
                    |r| {
                        if r.waiting_restore()
                            .is_some_and(|(restore, _)| restore == id)
                        {
                            r.fail_restore(reason, Some(self.edge.now()));
                            return Ok(true);
                        }
                        Ok(false)
                    },
                )
                .await;
            match settled {
                Ok(Some(true)) => {
                    self.place.restore_ended(self.id).await;
                    pick.state = PickState::Failed;
                    pick.reason = Some(reason.into());
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(store_id = %self.id, error = ?e, "a scope restore could not write its outcome");
                    pick.reason = Some(reason.into());
                }
            }
        }
        refresh_pick(self.edge, &mut pick).await;
        Ok(pick)
    }
}
