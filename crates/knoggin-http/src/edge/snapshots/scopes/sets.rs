// SPDX-License-Identifier: AGPL-3.0-only
use knoggin_state::snapshots::{SetRefused, SetState, SnapshotSet};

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
    stays_until: Option<Timestamp>,
}

#[derive(Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetFailedStore {
    store_id: StoreId,
    name: String,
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
        Actor::User(_) if edge.inner().config.role == Role::Local => "local",
        Actor::User(_) => "user",
    };
    WhoView { kind, name: None }
}

pub(super) async fn view(edge: &EdgeState, access: &ScopeAccess, set: SnapshotSet) -> SetView {
    let may_read = may_name(access, true).is_ok();
    let name = set
        .name
        .as_ref()
        .filter(|_| may_read)
        .map(|n| n.expose().clone());
    let at = Timestamp::from_millis(set.at_ms);
    SetView {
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
        failed_stores: stream::iter(set.failed)
            .map(|store_id| async move {
                SetFailedStore {
                    store_id,
                    name: access.store_name(edge, store_id).await,
                }
            })
            .buffered(BATCH)
            .collect()
            .await,
        stays_until: (!set.kept).then(|| Timestamp::from_millis(set.until_ms)),
    }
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

pub(super) async fn get_set(edge: EdgeState, access: ScopeAccess, id: Uuid) -> Answer {
    edge.place()?;
    json(
        StatusCode::OK,
        &view(&edge, &access, load(&edge, &access, id).await?.value).await,
    )
}

pub(super) async fn start(edge: EdgeState, access: ScopeAccess, body: SnapshotNow) -> Answer {
    owner_only(&edge, &access.caller)?;
    may_name(&access, body.name.is_some() || body.note.is_some())?;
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
        kept: body.keep == Some(true),
        state: SetState::Running,
        stores: 0,
        failed: Vec::new(),
        failed_count: 0,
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

    let accepted = view(&edge, &access, set.clone()).await;
    tokio::spawn(async move {
        let task = async {
            let mut current = load(&edge, &access, set.id).await?;
            let ids = access.stores(&edge).await?;
            let mut done = set.clone();
            for batch in ids.chunks(BATCH) {
                run_change(
                    &edge,
                    &access,
                    &*place,
                    &mut done,
                    &current,
                    batch,
                    Change::Capture,
                )
                .await;
                done.changed_ms = edge.now();
                current = db.save_set(&done, &current).await.map_err(state_error)?;
            }
            done.state = SetState::Done;
            db.save_set(&done, &current).await.map_err(state_error)?;
            Ok::<_, ApiError>(())
        };
        if let Err(e) = task.await {
            tracing::warn!(set_id = %set.id, error = ?e, "the snapshot set could not be finished");
        }
    });
    json(StatusCode::ACCEPTED, &accepted)
}

fn record_result(set: &mut SnapshotSet, id: StoreId, result: Result<bool, ApiError>, taking: bool) {
    match result {
        Ok(true) if taking => set.stores += 1,
        Err(e) => {
            set.failed_count += 1;
            if set.failed.len() < PAGE {
                set.failed.push(id);
            }
            tracing::warn!(store_id = %id, set_id = %set.id, error = ?e, "a snapshot set could not change this store");
        }
        _ => {}
    }
}

#[derive(Clone, Copy)]
enum Change {
    Capture,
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
    let a = match access.store(edge, id).await {
        Ok(a) => a,
        Err(e) if matches!(e.reason, Some("shared" | "deleted")) => {
            if !matches!(op, Change::Capture)
                && edge
                    .inner()
                    .stores
                    .get(id)
                    .await
                    .map_err(state_error)?
                    .is_some_and(|r| {
                        r.value
                            .marks
                            .iter()
                            .any(|m| live(m, edge.now()).any(|k| k.by == KeeperId::Set(set.id)))
                    })
            {
                return Err(e);
            }
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    if matches!(op, Change::Capture) {
        force_save(edge, place, id).await?;
    } else if !a
        .store
        .value
        .marks
        .iter()
        .any(|m| m.keepers.iter().any(|k| k.by == KeeperId::Set(set.id)))
    {
        return Ok(false);
    }
    let files = place.files(id).await?;
    let a = access.store(edge, id).await?;
    let caller = access.caller_now(edge).await?;
    let auth = knoggin_state::Users::guard(&caller.user);
    let guard = SnapshotScopes::set_guard(current);
    let record = &a.store.value;
    let config = &edge.inner().config;
    let now = edge.now();
    let kept = match op {
        Change::Capture => Some(set.kept),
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
    let ((point, charge), after) = edge
        .change_noted_with(
            record,
            |old, new| {
                let names = old
                    .marks
                    .iter()
                    .chain(&new.marks)
                    .filter(|m| m.keepers.iter().any(|k| k.by == keeper.by))
                    .filter_map(|m| m.name.name())
                    .collect::<std::collections::BTreeSet<_>>();
                names
                    .into_iter()
                    .flat_map(|name| mark_events(edge, Some(&a), name, old, new))
                    .collect()
            },
            |r| {
                access.check_record(r)?;
                let target = match op {
                    Change::Capture => r.newest.ok_or_else(no_snapshot)?,
                    _ => {
                        let Some(m) = r.marks.iter().find(|m| {
                            m.keepers
                                .iter()
                                .any(|k| k.by == keeper.by && k.live_at(now))
                        }) else {
                            return Ok((None, None));
                        };
                        m.name
                    }
                };
                let name = target.name().ok_or_else(ApiError::internal)?;
                if kept.is_none() || keeper.until_ms.is_some_and(|t| t <= now) {
                    r.release(target, keeper.by, now);
                    return Ok((Some(name), None));
                }
                let floor = r.floor_at(now).and_then(Newest::name);
                if floor.is_some_and(|f| name < f)
                    || !complete_restore_point(&restore_files(&files), name, floor)
                {
                    return Err(snapshot_gone().into());
                }
                let change = if kept == Some(true) {
                    let change = keep_in(
                        r,
                        target,
                        keeper,
                        restore_bytes(&files, name),
                        config.kept_snapshots_per_store,
                        now,
                    )?;
                    check_shared_keep(r, config.stored_bytes_per_shared_app, Some(&change))?;
                    change
                } else {
                    let previous = r
                        .marks
                        .iter()
                        .find(|m| m.name == target)
                        .and_then(|m| m.keep_for_undo(keeper.by));
                    r.keep(target, keeper, 0, now).map_err(marks_full)?;
                    KeepChange {
                        previous,
                        counted: false,
                    }
                };
                Ok((Some(name), Some(change)))
            },
            |_, _| Ok(vec![auth.clone(), guard.clone()]),
        )
        .await?;
    let Some(name) = point else { return Ok(false) };
    if let Some(charge) = charge {
        let checked = place.files(id).await;
        let valid = checked.as_ref().is_ok_and(|listed| {
            complete_restore_point(
                &restore_files(listed),
                name,
                after.value.floor_at(now).and_then(Newest::name),
            )
        });
        if !valid {
            undo_keep(edge, id, name, keeper, charge).await?;
            return Err(checked.err().unwrap_or_else(snapshot_gone));
        }
        fits_owner_after_keep(edge, &after.value, name, keeper, charge).await?;
    }
    Ok(true)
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
        let ids = access.stores(&edge).await?;
        next.state = SetState::Editing;
        next.changed_ms = edge.now();
        let pending = db.save_set(&next, &current).await.map_err(state_error)?;
        next.failed.clear();
        next.failed_count = 0;
        let (edge, access) = (edge.clone(), access.clone());
        tokio::spawn(async move {
            let mut pending = pending;
            for batch in ids.chunks(BATCH) {
                run_change(
                    &edge,
                    &access,
                    &*place,
                    &mut next,
                    &pending,
                    batch,
                    Change::Keep(keep),
                )
                .await;
                next.changed_ms = edge.now();
                pending = db.save_set(&next, &pending).await.map_err(state_error)?;
            }
            // Keep the set record while any indefinite entries may need release.
            if keep || next.failed_count == 0 {
                next.kept = keep;
            }
            next.state = SetState::Done;
            db.save_set(&next, &pending).await.map_err(state_error)
        })
        .await
        .map_err(|_| ApiError::internal())??
    } else {
        next.state = SetState::Done;
        db.save_set(&next, &current).await.map_err(state_error)?
    };
    json(StatusCode::OK, &view(&edge, &access, saved.value).await)
}

pub(super) async fn remove(edge: EdgeState, access: ScopeAccess, id: Uuid) -> Answer {
    owner_only(&edge, &access.caller)?;
    let place = edge.place()?;
    let current = load(&edge, &access, id).await?;
    if current.value.busy_at(edge.now()) {
        return Err(conflict("This set is already changing."));
    }
    let ids = access.stores(&edge).await?;
    let mut next = current.value.clone();
    next.state = SetState::Removing;
    next.changed_ms = edge.now();
    let db = db(&edge);
    let pending = db.save_set(&next, &current).await.map_err(state_error)?;
    next.failed.clear();
    next.failed_count = 0;
    tokio::spawn(async move {
        let mut pending = pending;
        for batch in ids.chunks(BATCH) {
            run_change(
                &edge,
                &access,
                &*place,
                &mut next,
                &pending,
                batch,
                Change::Remove,
            )
            .await;
            next.changed_ms = edge.now();
            pending = db.save_set(&next, &pending).await.map_err(state_error)?;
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

async fn run_change(
    edge: &EdgeState,
    access: &ScopeAccess,
    place: &dyn SnapshotPlace,
    next: &mut SnapshotSet,
    current: &Versioned<SnapshotSet>,
    ids: &[StoreId],
    op: Change,
) {
    let mut results = stream::iter(ids.iter().copied())
        .map(|id| async move { (id, change(edge, access, place, current, id, op).await) })
        .buffer_unordered(BATCH);
    while let Some((id, r)) = results.next().await {
        record_result(next, id, r, matches!(op, Change::Capture));
    }
}
