// SPDX-License-Identifier: AGPL-3.0-only
use knoggin_state::snapshots::{SetFailure, SetRefused, SetState, SnapshotSet};

use super::*;

#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[schema(as = SnapshotSet)]
#[ts(rename = "SnapshotSet")]
pub(crate) struct SetView {
    id: Uuid,
    scope: SnapshotScopeView,
    name: String,
    name_is_default: bool,
    note: Option<String>,
    taken_at: Timestamp,
    created_by: WhoView,
    kept: bool,
    /// `running`, `done`, `editing`, `removing` or `interrupted`.
    state: &'static str,
    stores: u64,
    failed: u64,
    failed_stores: Vec<SetFailedStore>,
    /// Identifies the failure rows and count represented by this response.
    failure_version: String,
    /// Opaque cursor for the next page of this outcome.
    next_failure_cursor: Option<String>,
    pending_keep: Option<bool>,
    stays_until: Option<Timestamp>,
}

#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetFailedStore {
    store_id: StoreId,
    name: String,
    reason: String,
}

#[derive(Deserialize, ToSchema, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetUpdate {
    #[serde(default, deserialize_with = "sent")]
    #[ts(optional)]
    name: Option<Option<String>>,
    #[serde(default, deserialize_with = "sent")]
    #[ts(optional)]
    note: Option<Option<String>>,
    #[ts(optional)]
    kept: Option<bool>,
}

fn may_name(access: &ScopeAccess, asked: bool) -> Result<(), ApiError> {
    if asked && matches!(access.scope, SnapshotScope::User(_)) && access.operator() {
        return Err(ApiError::permission_denied(
            "Names and notes are set by the owner of this scope.",
        ));
    }
    Ok(())
}

pub(super) fn who(edge: &EdgeState, access: &ScopeAccess, by: Actor) -> WhoView {
    let kind = match by {
        Actor::Local => "local",
        Actor::Key(_) => "key",
        Actor::Operator => "server_admin",
        Actor::User(user) if matches!(access.scope, SnapshotScope::User(owner) if owner != user) => {
            "server_admin"
        }
        Actor::User(_) if access.scope == SnapshotScope::Server => "server_admin",
        Actor::User(_) if edge.inner().config.role == Role::Local => "local",
        Actor::User(_) => "user",
    };
    WhoView { kind, name: None }
}

fn failure_version(set: &SnapshotSet) -> String {
    let run = set
        .failure_run
        .map_or_else(|| "legacy".into(), |run| run.to_string());
    format!("{}.{run}.{}", set.id, set.failed_count)
}

fn failures_changed() -> ApiError {
    conflict("The failed stores changed. Load the snapshot set again.")
        .with_reason("set_failures_changed")
}

pub(super) async fn view(
    edge: &EdgeState,
    access: &ScopeAccess,
    set: SnapshotSet,
    cursor: Option<&str>,
) -> Result<SetView, ApiError> {
    let version = failure_version(&set);
    let after = cursor
        .map(|cursor| {
            let (generation, store) = cursor.rsplit_once('.').ok_or_else(failures_changed)?;
            if generation != version {
                return Err(failures_changed());
            }
            parse_id("failureCursor", store).map(StoreId::from_uuid)
        })
        .transpose()?;
    let mut failures = if set.failed_count != 0 {
        let db = db(edge);
        let rows = db
            .set_failures(&set, after, PAGE + 1)
            .await
            .map_err(state_error)?;
        // An edit can retire rows while this page is being read. Use a fresh header
        // to reject a page whose generation or count changed during the query.
        let current = db.set(set.scope, set.id).await.map_err(state_error)?;
        if !current.is_some_and(|now| failure_version(&now.value) == version) {
            return Err(failures_changed());
        }
        rows
    } else {
        Vec::new()
    };
    let next_failure_cursor = if failures.len() > PAGE {
        failures.truncate(PAGE);
        failures
            .last()
            .map(|fail| format!("{version}.{}", fail.store))
    } else {
        None
    };
    let may_read = may_name(access, true).is_ok();
    let name = set
        .name
        .as_ref()
        .filter(|_| may_read)
        .map(|n| n.expose().clone());
    let at = Timestamp::from_millis(set.at_ms);
    Ok(SetView {
        id: set.id,
        scope: set.scope.into(),
        name_is_default: name.is_none(),
        name: name
            .unwrap_or_else(|| format!("All stores, {} UTC", at.utc_minute().unwrap_or_default())),
        note: set
            .note
            .as_ref()
            .filter(|_| may_read)
            .map(|n| n.expose().clone()),
        taken_at: at,
        created_by: who(edge, access, set.by),
        kept: set.kept,
        state: match set.state {
            state if state != SetState::Done && !set.busy_at(edge.now()) => "interrupted",
            SetState::Running => "running",
            SetState::Done => "done",
            SetState::Editing => "editing",
            SetState::Removing => "removing",
        },
        stores: set.stores,
        failed: set.failed_count,
        failed_stores: stream::iter(failures)
            .map(|fail| async move {
                SetFailedStore {
                    store_id: fail.store,
                    name: access.store_name(edge, fail.store).await,
                    reason: fail.reason,
                }
            })
            .buffered(BATCH)
            .collect()
            .await,
        failure_version: version,
        next_failure_cursor,
        pending_keep: set.pending_keep.filter(|_| set.state == SetState::Editing),
        stays_until: (!set.kept).then(|| Timestamp::from_millis(set.until_ms)),
    })
}

async fn load(
    edge: &EdgeState,
    access: &ScopeAccess,
    id: Uuid,
) -> Result<Versioned<SnapshotSet>, ApiError> {
    db(edge)
        .set(access.scope, id)
        .await
        .map_err(state_error)?
        .ok_or_else(|| ApiError::not_found("No such snapshot set"))
}

pub(super) async fn get_set(
    edge: EdgeState,
    access: ScopeAccess,
    id: Uuid,
    cursor: Option<String>,
) -> Answer {
    edge.place()?;
    json(
        StatusCode::OK,
        &view(
            &edge,
            &access,
            load(&edge, &access, id).await?.value,
            cursor.as_deref(),
        )
        .await?,
    )
}

pub(super) async fn start(edge: EdgeState, access: ScopeAccess, body: SnapshotNow) -> Answer {
    owner_only(&edge, &access.caller)?;
    may_name(&access, body.name.is_some() || body.note.is_some())?;
    let verb = snapshot_verb(&edge, body.full)?;
    let name = body
        .name
        .as_deref()
        .map(|s| checked_text("name", s).map(Sensitive::new))
        .transpose()?;
    let note = body
        .note
        .as_deref()
        .map(|s| checked_text("note", s).map(Sensitive::new))
        .transpose()?;
    let place = edge.place()?;
    access.check_target(&edge).await?;
    let now = edge.now();
    let set = SnapshotSet {
        id: Uuid::now_v7(),
        scope: access.scope,
        name,
        note,
        by: access.actor(&edge),
        at_ms: now,
        changed_ms: now,
        until_ms: now.saturating_add(edge.retention_ms()),
        kept: false,
        state: SetState::Running,
        stores: 0,
        failed: Vec::new(),
        failed_count: 0,
        failure_run: Some(Uuid::now_v7()),
        pending_keep: Some(body.keep.unwrap_or_default()),
    };
    let (max, gap) = if access.scope == SnapshotScope::Server {
        (20, 600_000)
    } else {
        (10, 60_000)
    };
    let db = db(&edge);
    db.start_set(&set, max, gap).await.map_err(|e| match e {
        SetRefused::Running => conflict("This scope is already taking a set."),
        SetRefused::Rate(wait) => {
            ApiError::new(Code::RateLimited, "A set was just started for this scope.")
                .with_retry_after(seconds(wait))
        }
        SetRefused::Limit => snapshot_limit(format!("This scope already has {max} snapshot sets.")),
        SetRefused::State(e) => state_error(e),
    })?;

    let accepted = view(&edge, &access, set.clone(), None).await?;
    tokio::spawn(async move {
        let task = async {
            let mut current = load(&edge, &access, set.id).await?;
            let ids = access.stores(&edge).await?;
            let mut done = set.clone();
            let mut kept = false;
            for batch in ids.chunks(BATCH) {
                let result = run_change(
                    &edge,
                    &access,
                    &*place,
                    &current,
                    batch,
                    Change::Capture(verb),
                )
                .await?;
                kept |= result.permanent;
                done.stores += result.captured;
                done.failed_count += result.failures.len() as u64;
                done.kept = kept;
                done.changed_ms = edge.now();
                current = db
                    .save_set_batch(&done, &current, &result.failures)
                    .await
                    .map_err(state_error)?;
            }
            done.pending_keep = None;
            done.state = SetState::Done;
            db.finish_set(&done, &current).await.map_err(state_error)?;
            Ok::<_, ApiError>(())
        };
        if let Err(e) = task.await {
            tracing::warn!(set_id = %set.id, error = ?e, "the snapshot set could not be finished");
        }
    });
    json(StatusCode::ACCEPTED, &accepted)
}

#[derive(Clone, Copy)]
enum Change {
    Capture(StoreVerb),
    Keep(bool),
    Remove,
}

async fn change(
    edge: &EdgeState,
    access: &ScopeAccess,
    place: &dyn SnapshotPlace,
    current: &Versioned<SnapshotSet>,
    id: StoreId,
    op: Change,
) -> Result<bool, ApiError> {
    let set = &current.value;
    // Check inclusion before any call to a container. A set can hold one point per
    // store, and a later change only touches the keeper with this set's ID.
    let clean = matches!(op, Change::Remove | Change::Keep(false));
    let acting = async {
        let mut a = if clean {
            let caller = access.caller_now(edge).await?;
            let a = edge.acting(&caller, id, Act::Manage).await?;
            check_cleanup(access.scope, &a.store.value)?;
            a
        } else {
            access.store(edge, id).await?
        };
        a.operator = access.operator();
        Ok::<_, ApiError>(a)
    };
    let a = match acting.await {
        Ok(a) => a,
        Err(e)
            if matches!(e.reason, Some("shared" | "deleted" | "left_scope"))
                || e.code == Code::NotFound =>
        {
            if !matches!(op, Change::Capture(_)) && has_keeper(edge, id, set.id, false).await? {
                return Err(e);
            }
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    let (a, captured) = if let Change::Capture(verb) = op {
        let captured = force_save(edge, place, id, verb).await?;
        let mut a = access.store(edge, id).await?;
        a.operator = access.operator();
        (a, captured)
    } else {
        if !a
            .store
            .value
            .marks
            .iter()
            .any(|m| m.keepers.iter().any(|k| k.by == KeeperId::Set(set.id)))
        {
            return Ok(false);
        }
        (a, None)
    };
    let caller = access.caller_now(edge).await?;
    let auth = knoggin_state::Users::guard(&caller.user);
    let guard = SnapshotScopes::set_guard(current);
    let record = &a.store.value;
    let config = &edge.inner().config;
    let now = edge.now();
    let kept = match op {
        Change::Capture(_) => Some(set.pending_keep.unwrap_or(set.kept)),
        Change::Keep(value) => Some(value),
        Change::Remove => None,
    };
    let keeper = Keeper {
        by: KeeperId::Set(set.id),
        operator: access.operator(),
        at_ms: now,
        until_ms: (kept != Some(true)).then_some(set.until_ms),
        request_id: Some(Uuid::now_v7()),
    };
    if kept.is_none() || keeper.until_ms.is_some_and(|t| t <= now) {
        let uncharged = record
            .marks
            .iter()
            .flat_map(|m| &m.keepers)
            .filter(|k| k.by == keeper.by)
            .all(|k| k.operator || !keeps(k));
        if uncharged {
            let (found, _) = edge
                .change_noted_with(
                    record,
                    |old, new| set_events(edge, &a, keeper.by, old, new),
                    |r| {
                        check_cleanup(access.scope, r)?;
                        if r.marks
                            .iter()
                            .flat_map(|m| &m.keepers)
                            .any(|k| k.by == keeper.by && !k.operator && keeps(k))
                        {
                            return Err(Refused(ApiError::unavailable(2)));
                        }
                        let mut found = false;
                        r.marks.retain_mut(|m| {
                            let before = m.keepers.len();
                            m.keepers.retain(|k| k.by != keeper.by);
                            if m.keepers.len() == before {
                                return true;
                            }
                            found = true;
                            !m.keepers.is_empty()
                                || m.counted_bytes != 0
                                || m.delete_due_ms.is_some()
                                || m.keep_until_ms.is_some_and(|until| until > now)
                        });
                        Ok(found)
                    },
                    |_, _| Ok(vec![auth.clone(), guard.clone()]),
                )
                .await?;
            return Ok(found);
        }
    }
    let ((point, charge), after, files) = change_with_listing(
        edge,
        record,
        place,
        kept == Some(true) && !keeper.operator,
        |old, new| set_events(edge, &a, keeper.by, old, new),
        &[auth, guard],
        |r, files| {
            if clean {
                check_cleanup(access.scope, r)?;
            } else {
                access.check_record(r)?;
            }
            let target = match op {
                Change::Capture(_) => captured
                    .map(Newest::from)
                    .or(r.newest)
                    .ok_or_else(no_snapshot)?,
                _ => {
                    let Some(m) = r.marks.iter().find(|m| {
                        m.keepers
                            .iter()
                            .any(|k| k.by == keeper.by && k.live_at(now))
                    }) else {
                        r.drop_spent_marks(now);
                        return Ok((None, None));
                    };
                    m.name
                }
            };
            let name = target.name().ok_or_else(ApiError::internal)?;
            if kept.is_none() || keeper.until_ms.is_some_and(|t| t <= now) {
                r.release(target, keeper.by, now);
                r.recount_kept(files, now)
                    .ok_or(MarkRefused::StaleListing)?;
                return Ok((Some(name), None));
            }
            let floor = r.floor_at(now).and_then(Newest::name);
            if floor.is_some_and(|f| name < f) {
                return Err(snapshot_gone().into());
            }
            if !complete_restore_point(r, &restore_files(files), name, now)
                || captured.is_some() && !files.iter().any(|f| f.name == name && f.prev.is_none())
            {
                return Err(MarkRefused::StaleListing);
            }
            if matches!(op, Change::Keep(_))
                && r.marks.iter().any(|m| {
                    m.name == target
                        && live(m, now).any(|k| {
                            k.by == keeper.by
                                && k.until_ms == keeper.until_ms
                                && k.operator == keeper.operator
                        })
                })
            {
                return Ok((Some(name), None));
            }
            let change = if kept == Some(true) {
                keep_in(
                    r,
                    target,
                    keeper,
                    files,
                    config.kept_snapshots_per_store,
                    now,
                )?
            } else {
                let previous = r
                    .marks
                    .iter()
                    .find(|m| m.name == target)
                    .and_then(|m| m.keep_for_undo(keeper.by));
                r.keep(target, keeper, 0, now).map_err(marks_full)?;
                r.recount_kept(files, now)
                    .ok_or(MarkRefused::StaleListing)?;
                KeepChange { previous }
            };
            Ok((Some(name), Some(change)))
        },
    )
    .await?;
    let Some(name) = point else { return Ok(false) };
    if let Some(charge) = charge {
        check_kept_path(edge, place, &after.value, name, keeper, charge, &files).await?;
    }
    Ok(true)
}

fn check_cleanup(scope: SnapshotScope, r: &StoreRecord) -> Result<(), ApiError> {
    if let SnapshotScope::User(user) = scope {
        if r.user_id != user {
            return Err(
                ApiError::permission_denied("This store left the scope.").with_reason("left_scope")
            );
        }
        if r.shared {
            return Err(conflict("This app is shared.").with_reason("shared"));
        }
    }
    Ok(())
}

fn set_events(
    edge: &EdgeState,
    a: &Acting,
    keeper: KeeperId,
    old: &StoreRecord,
    new: &StoreRecord,
) -> Vec<AppEvent> {
    let names = old
        .marks
        .iter()
        .chain(&new.marks)
        .filter(|m| m.keepers.iter().any(|k| k.by == keeper))
        .filter_map(|m| m.name.name())
        .collect::<std::collections::BTreeSet<_>>();
    names
        .into_iter()
        .flat_map(|name| mark_events(edge, Some(a), name, old, new))
        .collect()
}

async fn has_keeper(
    edge: &EdgeState,
    id: StoreId,
    set: Uuid,
    permanent: bool,
) -> Result<bool, ApiError> {
    let record = edge.inner().stores.get(id).await.map_err(state_error)?;
    let now = edge.now();
    Ok(record.is_some_and(|r| {
        let floor = r.value.floor_at(now);
        r.value.marks.iter().any(|m| {
            (!permanent || floor.is_none_or(|f| m.name >= f))
                && live(m, now).any(|k| k.by == KeeperId::Set(set) && (!permanent || keeps(k)))
        })
    }))
}

pub(super) async fn edit(
    edge: EdgeState,
    access: ScopeAccess,
    id: Uuid,
    body: SetUpdate,
) -> Answer {
    owner_only(&edge, &access.caller)?;
    may_name(&access, body.name.is_some() || body.note.is_some())?;
    let place = edge.place()?;
    let current = load(&edge, &access, id).await?;
    if current.value.busy_at(edge.now()) {
        return Err(conflict("This set is already changing."));
    }
    let mut next = current.value.clone();
    if let Some(name) = body.name {
        next.name = name
            .as_deref()
            .map(|s| checked_text("name", s).map(Sensitive::new))
            .transpose()?;
    }
    if let Some(note) = body.note {
        next.note = note
            .as_deref()
            .map(|s| checked_text("note", s).map(Sensitive::new))
            .transpose()?;
    }
    let db = db(&edge);
    let saved = if let Some(keep) = body.kept {
        next.state = SetState::Editing;
        next.changed_ms = edge.now();
        next.pending_keep = Some(keep);
        let pending = db.save_set(&next, &current).await.map_err(state_error)?;
        let (edge, access) = (edge.clone(), access.clone());
        tokio::spawn(async move {
            let ids = db.cleanup_stores(access.scope).await.map_err(state_error)?;
            let mut pending = db.drain_set_failures(&pending).await.map_err(state_error)?;
            let mut next = new_outcome(&pending.value);
            let mut kept = false;
            for batch in ids.chunks(BATCH) {
                let result =
                    run_change(&edge, &access, &*place, &pending, batch, Change::Keep(keep))
                        .await?;
                kept |= result.permanent;
                next.failed_count += result.failures.len() as u64;
                next.changed_ms = edge.now();
                pending = db
                    .save_set_batch(&next, &pending, &result.failures)
                    .await
                    .map_err(state_error)?;
            }
            next.kept = kept;
            next.pending_keep = None;
            next.state = SetState::Done;
            db.finish_set(&next, &pending).await.map_err(state_error)
        })
        .await
        .map_err(|_| ApiError::internal())??
    } else {
        db.save_set(&next, &current).await.map_err(state_error)?
    };
    json(
        StatusCode::OK,
        &view(&edge, &access, saved.value, None).await?,
    )
}

fn new_outcome(prior: &SnapshotSet) -> SnapshotSet {
    let mut next = prior.clone();
    next.failed.clear();
    next.failed_count = 0;
    next.failure_run = Some(Uuid::now_v7());
    next
}

pub(super) async fn remove(edge: EdgeState, access: ScopeAccess, id: Uuid) -> Answer {
    owner_only(&edge, &access.caller)?;
    let place = edge.place()?;
    let current = load(&edge, &access, id).await?;
    if current.value.busy_at(edge.now()) {
        return Err(conflict("This set is already changing."));
    }
    let db = db(&edge);
    let mut next = current.value.clone();
    next.state = SetState::Removing;
    next.changed_ms = edge.now();
    next.pending_keep = None;
    let pending = db.save_set(&next, &current).await.map_err(state_error)?;
    tokio::spawn(async move {
        let ids = db.cleanup_stores(access.scope).await.map_err(state_error)?;
        let mut pending = db.drain_set_failures(&pending).await.map_err(state_error)?;
        let mut next = new_outcome(&pending.value);
        for batch in ids.chunks(BATCH) {
            let result =
                run_change(&edge, &access, &*place, &pending, batch, Change::Remove).await?;
            next.failed_count += result.failures.len() as u64;
            next.changed_ms = edge.now();
            pending = db
                .save_set_batch(&next, &pending, &result.failures)
                .await
                .map_err(state_error)?;
        }
        if next.failed_count != 0 {
            next.changed_ms = edge.now().saturating_sub(5 * 60_000);
            db.save_set(&next, &pending).await.map_err(state_error)?;
            return Err(ApiError::unavailable(2));
        }
        db.remove_set(&pending).await.map_err(state_error)
    })
    .await
    .map_err(|_| ApiError::internal())??;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Default)]
struct BatchResult {
    captured: u64,
    permanent: bool,
    failures: Vec<SetFailure>,
}

async fn run_change(
    edge: &EdgeState,
    access: &ScopeAccess,
    place: &dyn SnapshotPlace,
    current: &Versioned<SnapshotSet>,
    ids: &[StoreId],
    op: Change,
) -> Result<BatchResult, ApiError> {
    let mut batch = BatchResult::default();
    let mut results = stream::iter(ids.iter().copied())
        .map(|id| async move {
            let result = change(edge, access, place, current, id, op).await;
            // The recheck shares the state database with sibling writes. Keep polling
            // them while reading the keeper so a write can release its database lock.
            let permanent = if result.is_err() && !matches!(op, Change::Remove) {
                has_keeper(edge, id, current.value.id, true).await?
            } else {
                false
            };
            Ok::<_, ApiError>((id, result, permanent))
        })
        .buffer_unordered(BATCH);
    while let Some(outcome) = results.next().await {
        let (id, result, permanent) = outcome?;
        // An inconclusive path check can leave an approved keeper in place.
        batch.permanent |= permanent;
        match result {
            Ok(true) if matches!(op, Change::Capture(_)) => {
                batch.captured += 1;
                batch.permanent |= current.value.pending_keep == Some(true);
            }
            Ok(true) if matches!(op, Change::Keep(true)) => batch.permanent = true,
            Ok(_) => {}
            Err(e) => {
                batch.failures.push(SetFailure {
                    store: id,
                    reason: e.reason.unwrap_or_else(|| e.code.as_str()).into(),
                });
                tracing::warn!(store_id = %id, set_id = %current.value.id, error = ?e, "a snapshot set could not change this store");
            }
        }
    }
    Ok(batch)
}
