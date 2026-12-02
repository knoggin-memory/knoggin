// SPDX-License-Identifier: AGPL-3.0-only
use knoggin_http::edge::snapshots::ScopeSelection;
use knoggin_state::snapshots::{
    JobState, PickState, ScopePick, ScopeRestore, ScopeTarget, ScopeTotals, SnapshotScope,
    SnapshotScopes,
};

use super::*;

/// The action of an offline scoped restore.
#[derive(Debug, Clone, Copy)]
pub enum ScopeOperation {
    /// Pick each store's last retained point at or before this time.
    At(Timestamp),
    /// Undo a scope restore by ID.
    Undo(Uuid),
}

impl Admin {
    async fn scope_stores(&self, scope: SnapshotScope) -> Result<Vec<StoreId>, AdminError> {
        match scope {
            SnapshotScope::User(user) => {
                let records = self.stores.list(user).await?;
                if records.is_empty() {
                    return Err(AdminError::Refused(format!("There is no user {user}.")));
                }
                Ok(records.into_iter().map(|s| s.value.id).collect())
            }
            SnapshotScope::Server => Ok(knoggin_state::thin_targets(&*self.db)
                .await?
                .into_iter()
                .map(|s| s.store)
                .collect()),
        }
    }

    /// Lists a scope's sets and the stores' restore points, with their bucket paths.
    pub async fn scope_snapshots(
        &self,
        scope: SnapshotScope,
        days: u32,
    ) -> Result<Value, AdminError> {
        let sets: Vec<_> = self.scopes.sets(scope).await?.into_iter().map(|s| {
            let set = s.value;
            json!({"id": set.id, "takenAt": Timestamp::from_millis(set.at_ms),
                "stores": set.stores, "failed": set.failed_count, "kept": set.kept, "state": set.state})
        }).collect();
        let mut stores = Vec::new();
        for id in self.scope_stores(scope).await? {
            let r = self.record(id).await?;
            if let Some(reason) = exclusion(scope, &r) {
                stores.push(json!({"storeId": id, "state": "skipped", "reason": reason}));
            } else {
                let items = self.snapshots(id, days).await?;
                stores.push(json!({"storeId": id, "items": items["items"]}));
            }
        }
        Ok(json!({ "sets": sets, "stores": stores }))
    }

    /// Runs with the state database and bucket alone. Waiting restores take effect on
    /// the next open, after the store's previous container has parked.
    pub async fn restore_scope(
        &self,
        scope: SnapshotScope,
        operation: ScopeOperation,
        flags: RestoreFlags,
        retention_days: u32,
    ) -> Result<Value, AdminError> {
        if flags.below_floor {
            return Err(AdminError::Refused(
                "Choose one store to restore below its forget floor.".into(),
            ));
        }
        let original = match operation {
            ScopeOperation::At(_) => None,
            ScopeOperation::Undo(id) => Some(
                self.scopes
                    .restore(scope, id)
                    .await?
                    .filter(|r| r.value.state == JobState::Done && !r.value.dry_run)
                    .ok_or_else(|| {
                        AdminError::Refused(
                            "No completed restore with that ID in this scope.".into(),
                        )
                    })?
                    .value,
            ),
        };
        let target = match operation {
            ScopeOperation::At(at) => ScopeTarget::At(at.millis()),
            ScopeOperation::Undo(_) => original.as_ref().ok_or(StateError::NotFound)?.target,
        };
        let now = self.now();
        let mut job = ScopeRestore {
            id: Uuid::now_v7(),
            scope,
            target,
            by: Actor::Operator,
            at_ms: now,
            dry_run: false,
            undo_forgets: flags.undo_forgets,
            preview: None,
            undoes: original.as_ref().map(|o| o.id),
            execution: None,
            worker: Uuid::now_v7(),
            heartbeat_ms: now,
            state: JobState::Running,
            finished_ms: None,
            totals: ScopeTotals::default(),
        };
        let mut header = self.scopes.save_restore(&job, None).await?;
        let ids = self.scope_stores(scope).await?;
        let mut results = Vec::new();
        for id in ids {
            let outcome = self.scope_store(&job, id, retention_days).await;
            let pick = match outcome {
                Ok(Some(pick)) => pick,
                Ok(None) => continue,
                Err(e) => {
                    let mut p = skipped(id, "restore_failed");
                    p.state = PickState::Failed;
                    tracing::warn!(store_id = %id, error = %e, "the operator could not restore a store");
                    p
                }
            };
            job.totals.add(&pick);
            job.heartbeat_ms = self.now();
            header = self
                .scopes
                .save_batch(&job, &header, std::slice::from_ref(&pick))
                .await?;
            results.push(
                json!({"storeId": id, "state": pick.state, "reason": pick.reason,
                "snapshot": pick.point.and_then(Newest::name).map(|n| n.to_string())}),
            );
        }
        job.state = JobState::Done;
        job.finished_ms = Some(self.now());
        self.scopes.finish_restore(&job, &header).await?;
        Ok(json!({"id": job.id, "state": "done", "stores": results,
            "totals": {"stores": job.totals.stores, "waiting": job.totals.waiting,
                "restored": job.totals.restored, "failed": job.totals.failed,
                "unchanged": job.totals.unchanged, "skipped": job.totals.skipped}}))
    }

    async fn scope_store(
        &self,
        job: &ScopeRestore,
        id: StoreId,
        days: u32,
    ) -> Result<Option<ScopePick>, AdminError> {
        let expected = if let Some(original) = job.undoes {
            let Some(id) = self
                .scopes
                .pick(original, id)
                .await?
                .and_then(|p| p.restore)
            else {
                return Ok(None);
            };
            Some(id)
        } else {
            None
        };
        let record = self.record(id).await?;
        if let Some(reason) = exclusion(job.scope, &record) {
            return Ok(Some(skipped(id, reason)));
        }
        let now = self.now();
        let mut pick = if let Some(expected) = expected {
            let Some(last) = record
                .last_restore
                .as_ref()
                .filter(|l| l.id == expected && l.scope_restore == job.undoes)
            else {
                return Ok(Some(skipped(id, "restored_again")));
            };
            if last.state == RestoreState::Waiting {
                let mut p = skipped(id, "cancelled");
                p.state = PickState::Cancelled;
                p.reason = None;
                self.write_scope(job, &record, &p, AppAction::RestoreCancelled, |r| {
                    if !r
                        .last_restore
                        .as_ref()
                        .is_some_and(|l| l.id == expected && l.state == RestoreState::Waiting)
                    {
                        return Err(AdminError::Refused(RESTORE_NOT_AN_UNDO.into()));
                    }
                    r.cancel_restore(Some(now));
                    Ok(())
                })
                .await?;
                return Ok(Some(p));
            }
            let Some(before) = last.before.filter(|_| last.state == RestoreState::Done) else {
                return Ok(Some(skipped(id, "nothing_to_undo")));
            };
            let mut p = skipped(id, "snapshot_gone");
            p.point = Some(before);
            p
        } else {
            skipped(id, "no_snapshot_before")
        };
        let files: Vec<_> = labelled(&*self.storage, &record, days, Timestamp::from_millis(now))
            .await?
            .into_iter()
            .map(|(file, _)| file)
            .collect();
        let selection = ScopeSelection {
            scope: job.scope,
            target: job.target,
            undo_forgets: job.undo_forgets,
            retention_days: days,
            now_ms: now,
        };
        if expected.is_none() {
            let lease = Leases::new(self.db.clone()).get(record.slot()).await?;
            // When the router is down, a warm container may have unsaved writes.
            let may_have_unsaved = lease.is_some_and(|l| l.value.state != LeaseState::Parked);
            pick = selection.pick(&record, &files, may_have_unsaved);
            if pick.state != PickState::Ready {
                return Ok(Some(pick));
            }
        }
        let Some(target) = pick.point else {
            return Ok(Some(pick));
        };
        let Some(file) = files.iter().find(|f| Some(f.name) == target.name()) else {
            return Ok(Some(skipped(id, "snapshot_gone")));
        };
        pick.taken_ms = Some(file.last_modified.millis());
        pick.forgotten = record.holds_forgotten(target);
        if pick.forgotten && !job.undo_forgets {
            return Ok(Some(skipped(id, "would_undo_forget")));
        }
        let child = Uuid::now_v7();
        pick.state = PickState::Waiting;
        pick.reason = None;
        pick.restore = Some(child);
        let ask = RestoreAsk {
            id: child,
            target,
            by: Actor::Operator,
            person: true,
            undo_forgets: job.undo_forgets,
            below_floor: false,
            undoes: expected,
            scope_restore: Some(job.id),
        };
        let action = if expected.is_some() {
            AppAction::RestoreUndone
        } else {
            AppAction::RestoreStarted
        };
        self.write_scope(job, &record, &pick, action, |r| {
            if r.newest != record.newest || r.forget_epoch != record.forget_epoch {
                return Err(AdminError::Refused(
                    "The store changed while choosing its restore point.".into(),
                ));
            }
            restore_checks(r, &ask, now)
        })
        .await?;
        if let Err(e) = self.park_for_restore(&record).await {
            tracing::warn!(store_id = %id, error = %e, "the restore is scheduled but a park could not be requested");
            pick.reason = Some("park_pending".into());
        }
        Ok(Some(pick))
    }

    async fn write_scope(
        &self,
        job: &ScopeRestore,
        record: &StoreRecord,
        pick: &ScopePick,
        action: AppAction,
        mut apply: impl FnMut(&mut StoreRecord) -> Result<(), AdminError>,
    ) -> Result<(), AdminError> {
        let detail = json!({"restore": pick.restore, "scopeRestore": job.id});
        self.update_with_notes(
            record.user_id,
            record.id,
            |r| {
                if let Some(reason) = exclusion(job.scope, r) {
                    return Err(AdminError::Refused(reason.into()));
                }
                apply(r)
            },
            |_, _| {
                let mut events = vec![self.admin_event(action, &detail)];
                if pick.forgotten && job.undo_forgets {
                    events.push(self.admin_event(AppAction::ForgetUndone, &detail));
                }
                events
            },
            vec![SnapshotScopes::pick_write(
                job.id,
                pick,
                Some(self.now().saturating_add(30 * MILLIS_PER_DAY)),
            )?],
        )
        .await
    }
}

fn exclusion(scope: SnapshotScope, r: &StoreRecord) -> Option<&'static str> {
    if r.deleted_at_ms.is_some() {
        return Some("deleted");
    }
    if let SnapshotScope::User(user) = scope {
        if r.user_id != user {
            return Some("permission_denied");
        }
        if r.shared {
            return Some("shared");
        }
    }
    None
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
    }
}
