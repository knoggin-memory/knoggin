// SPDX-License-Identifier: AGPL-3.0-only
//! The `knoggin admin` commands that act on a server: restore, key rotation,
//! `retire-before` with its wait and stop, the snapshot list and the self-test with its six bucket checks. They
//! read and write the state
//! database, the bucket and the key provider directly; where a running router must act,
//! they write a request that the reconcile loop carries out. The binary prints.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use knoggin_core::snapshot::RetainedBecause;
use knoggin_core::snapshot::{SnapshotFile, SnapshotName, SnapshotObject, path};
use knoggin_core::time::MILLIS_PER_DAY;
use knoggin_core::{Sensitive, StoreId, Timestamp, UserId};
use knoggin_crypto::source::{FileRule, SourceError, read_key_file, replace_key_file};
use knoggin_crypto::{KeyProvider, LocalKeyProvider, MasterKeySet};
use knoggin_state::cleanup::CopyRequest;
use knoggin_state::record::{
    Actor, AppAction, AppEvent, BeginRefused, CleanupReason, ContainerState, FullCopyRequest,
    FullCopyResult, LeaseState, Newest, ParkReason, RestoreAsk, RestoreRefused, RestoreState,
    Rollout, Slot, StoreRecord,
};
use knoggin_state::{
    Clock, Containers, FieldKeys, Leases, Members, Meta, StateDb, StateError, Stores, reseal,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::launcher::{LaunchHandle, Launcher};
use crate::storage::{ObjectStorage, SignedRequest, StorageError, names};

mod scopes;
pub use scopes::ScopeOperation;

/// How long `restore` waits for the owner's lease to be parked.
pub const RESTORE_WAIT: Duration = Duration::from_secs(150);

/// How often `retire-before --wait` and `--stop-all` look again.
pub const RETIRE_POLL: Duration = Duration::from_secs(2);

/// How long `retire-before --stop-all` waits for the stopped user containers to go.
pub const STOP_ALL_WAIT: Duration = Duration::from_secs(150);

/// The CLI polls through a bounded wait for each batch of admitted full-copy jobs.
pub fn full_copy_poll_seconds(count: usize) -> u64 {
    let batches = u64::try_from(count.div_ceil(crate::lease::SYSTEM_JOBS)).unwrap_or(u64::MAX);
    batches.max(1).saturating_mul(180).saturating_add(30)
}

/// The refusal of a second restore.
pub const RESTORE_WAITING: &str =
    "A restore is already waiting for this store. Cancel it first with --cancel.";
/// The refusal of a target below the floor.
pub const RESTORE_BELOW_FLOOR: &str =
    "This snapshot is older than a forget made more than a day ago and is being removed.";
/// The refusal of a target from before a forget, without `--undo-forgets`.
pub const RESTORE_UNDOES_FORGETS: &str = "This snapshot is from before a forget. Restoring it \
     brings the forgotten memories back. Add --undo-forgets to go ahead.";
/// The refusal of a cancelled restore's copy that a ninth one pushed out, whatever the flags.
pub const RESTORE_EVICTED: &str = "This snapshot is a copy left by a cancelled restore and is \
     being removed. It holds what the snapshot that restore named holds: restore that one \
     instead, with --undo-forgets if it is from before a forget, within a day of that forget.";

/// The refusal of a restore of a store marked deleted.
pub const RESTORE_DELETED: &str = "The store is marked deleted. Undo the deletion first.";
/// The refusal of an undo that does not name the store's last finished restore.
pub const RESTORE_NOT_AN_UNDO: &str =
    "Only the store's last finished restore can be undone, by its ID.";

/// What a person confirmed for a restore.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestoreFlags {
    /// Forgotten memories may come back (`--undo-forgets`).
    pub undo_forgets: bool,
    /// Lower the floor to a snapshot brought back from bucket versions (`--below-floor`,
    /// only together with `undo_forgets`).
    pub below_floor: bool,
}

/// Why an admin command failed.
#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    /// The state database failed.
    #[error("the state database: {0}")]
    State(#[from] StateError),
    /// The bucket failed.
    #[error("the bucket: {0}")]
    Storage(#[from] StorageError),
    /// The key file or the key provider failed.
    #[error("the master key: {0}")]
    Keys(String),
    /// What the command was asked cannot be done; the message says why.
    #[error("{0}")]
    Refused(String),
}

/// Parses `<generation>-<sequence>`, padding shorter numbers to 10 digits.
pub fn parse_snapshot(text: &str) -> Result<SnapshotName, AdminError> {
    let bad = || AdminError::Refused(format!("{text:?} is not <generation>-<sequence>"));
    let (g, s) = text.trim().split_once('-').ok_or_else(bad)?;
    let number = |p: &str| {
        if p.is_empty() || p.len() > 10 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        p.parse::<u64>().map_err(|_| bad())
    };
    SnapshotName::new(number(g)?, number(s)?).map_err(|_| bad())
}

/// What `retire-before` sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetireBefore {
    /// The current time.
    Now,
    /// A time given in RFC 3339.
    At(Timestamp),
    /// Removes the value.
    Clear,
}

impl std::str::FromStr for RetireBefore {
    type Err = AdminError;

    fn from_str(text: &str) -> Result<Self, AdminError> {
        match text {
            "now" => Ok(Self::Now),
            "clear" => Ok(Self::Clear),
            t => Timestamp::parse_rfc3339(t).map(Self::At).map_err(|_| {
                AdminError::Refused(format!(
                    "{t:?} is not `now`, `clear` or an RFC 3339 time such as 2026-11-23T10:00:00Z"
                ))
            }),
        }
    }
}

/// The admin commands' view of a deployment: the state database (with the field key,
/// which the admin commands unwrap at start), the bucket and a clock.
pub struct Admin {
    /// The state database.
    pub db: Arc<dyn StateDb>,
    /// Stores, sealed with the field key.
    pub stores: Stores,
    /// People in shared apps, and their changes.
    pub members: Members,
    /// The bucket.
    pub storage: Arc<dyn ObjectStorage>,
    /// The time.
    pub clock: Clock,
    scopes: knoggin_state::snapshots::SnapshotScopes,
    maintenance: crate::maintenance::HostedMaintenance,
}

impl std::fmt::Debug for Admin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Admin").finish_non_exhaustive()
    }
}

/// What `restore` found once it had written the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// The owner's lease is parked: the next open loads the chosen snapshot.
    Parked,
    /// The lease did not park in time: the restore takes effect when the user's container
    /// next parks.
    Waiting,
}

impl Admin {
    /// Over `db` with the field keys, and the bucket.
    pub fn new(
        db: Arc<dyn StateDb>,
        fields: Arc<FieldKeys>,
        storage: Arc<dyn ObjectStorage>,
        clock: Clock,
    ) -> Self {
        Self {
            scopes: knoggin_state::snapshots::SnapshotScopes::new(db.clone(), fields.clone()),
            stores: Stores::new(db.clone(), fields.clone()),
            members: Members::new(db.clone(), fields),
            db,
            storage,
            clock,
            maintenance: Default::default(),
        }
    }

    /// Uses the same maintenance authority as the router.
    pub fn with_maintenance(mut self, maintenance: crate::maintenance::HostedMaintenance) -> Self {
        self.maintenance = maintenance;
        self
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    /// Writes `decide` into the record of `store`, which sits under `user`, with the entries
    /// of "Changes to this app" that `events` finds between the record as read and as
    /// decided: in the same write for an app that is shared or was until this change, and
    /// as audit lines once it is done.
    async fn update_noted<R>(
        &self,
        user: UserId,
        store: StoreId,
        decide: impl FnMut(&mut StoreRecord) -> Result<R, AdminError>,
        events: impl Fn(&StoreRecord, &StoreRecord) -> Vec<AppEvent>,
    ) -> Result<R, AdminError> {
        self.update_with_notes(user, store, decide, events, Vec::new())
            .await
    }

    async fn update_with_notes<R>(
        &self,
        user: UserId,
        store: StoreId,
        decide: impl FnMut(&mut StoreRecord) -> Result<R, AdminError>,
        events: impl Fn(&StoreRecord, &StoreRecord) -> Vec<AppEvent>,
        extra: Vec<knoggin_state::Write>,
    ) -> Result<R, AdminError> {
        let noted = Mutex::new(Vec::new());
        let (done, _) = self
            .stores
            .update_with(user, store, decide, |old, new| {
                let found = events(&old.value, new);
                let mut writes = if old.value.shared || new.shared {
                    found
                        .iter()
                        .map(|e| self.members.event_write(store, e))
                        .collect::<Result<Vec<_>, _>>()?
                } else {
                    Vec::new()
                };
                writes.extend(extra.iter().cloned());
                *noted.lock().unwrap_or_else(PoisonError::into_inner) = found;
                Ok(writes)
            })
            .await?;
        for e in noted.into_inner().unwrap_or_else(PoisonError::into_inner) {
            knoggin_http::edge::audit(store, &e);
        }
        Ok(done)
    }

    /// An entry of `action` by the server admin, now.
    fn admin_event(&self, action: AppAction, detail: &Value) -> AppEvent {
        AppEvent {
            id: Uuid::now_v7(),
            at_ms: self.now(),
            actor: None,
            actor_key: None,
            as_server_admin: true,
            action,
            subject: None,
            detail: Some(Sensitive::new(detail.to_string())),
        }
    }

    async fn record(&self, store: StoreId) -> Result<StoreRecord, AdminError> {
        Ok(self
            .stores
            .get(store)
            .await?
            .ok_or_else(|| AdminError::Refused(format!("there is no store {store}")))?
            .value)
    }

    /// Asks the reconcile leader to compact one store, or all active stores. The same
    /// request survives a disconnected CLI and is joined by a retry while in progress.
    pub async fn request_full_copies(
        &self,
        store: Option<StoreId>,
    ) -> Result<Vec<(StoreId, Uuid)>, AdminError> {
        if !self.maintenance.enabled() {
            return Err(AdminError::Refused(
                knoggin_http::edge::snapshots::HOSTED_FULL_COPY_UNAVAILABLE.into(),
            ));
        }
        let ids = match store {
            Some(id) => vec![id],
            None => knoggin_state::erase::maintenance_store_ids(&*self.db).await?,
        };
        let retention = full_copy_poll_seconds(ids.len()).saturating_mul(1000);
        let retain_until_ms = self
            .now()
            .saturating_add(i64::try_from(retention).unwrap_or(i64::MAX))
            .saturating_add(MILLIS_PER_DAY);
        let mut requests = Vec::new();
        for id in ids {
            let next = FullCopyRequest {
                id: Uuid::now_v7(),
                result: None,
            };
            let request = self
                .stores
                .update_current_cleanup(id, |r, cleanup| {
                    if r.deleted_at_ms.is_some() {
                        return Ok(None);
                    }
                    let mut request = cleanup
                        .full_copy
                        .filter(|p| p.request.result.is_none())
                        .unwrap_or(CopyRequest {
                            request: next,
                            retain_until_ms,
                        });
                    request.retain_until_ms = request.retain_until_ms.max(retain_until_ms);
                    cleanup.full_copy = Some(request);
                    Ok(Some(request.request.id))
                })
                .await?;
            match request {
                Some(Some(request)) => requests.push((id, request)),
                Some(None) if store.is_some() => {
                    return Err(AdminError::Refused(RESTORE_DELETED.into()));
                }
                None if store.is_some() => {
                    return Err(AdminError::Refused(format!("there is no store {id}")));
                }
                _ => {}
            }
        }
        Ok(requests)
    }

    /// The durable answer to a full-copy request, if the router has finished it.
    pub async fn full_copy_result(
        &self,
        store: StoreId,
        request: Uuid,
    ) -> Result<Option<FullCopyResult>, AdminError> {
        let r = self.record(store).await?;
        if r.deleted_at_ms.is_some() {
            return Err(AdminError::Refused(RESTORE_DELETED.into()));
        }
        let cleanup = self.stores.snapshot_cleanup(&r).await?;
        let result = match cleanup.full_copy.filter(|p| p.request.id == request) {
            Some(current) => current.request.result,
            None => Some(
                self.stores
                    .completed_full_copy(store, request)
                    .await?
                    .ok_or_else(|| {
                        AdminError::Refused(format!(
                            "there is no retained result for request {request} of {store}"
                        ))
                    })?,
            ),
        };
        Ok(match result {
            Some(
                FullCopyResult::Done {
                    verified: false, ..
                }
                | FullCopyResult::Done {
                    committed: None, ..
                },
            ) => Some(FullCopyResult::Failed(CleanupReason::Unknown)),
            result => result,
        })
    }

    /// `admin restore --store <id> --snapshot <name>`, the operator's part of a restore:
    /// checks the object exists, writes the restore after the checks of [`restore_checks`]
    /// in the same record update, asks the container that serves the store to park, and
    /// waits up to `wait` for the lease to be parked.
    pub async fn restore(
        &self,
        store: StoreId,
        snapshot: SnapshotName,
        flags: RestoreFlags,
        wait: Duration,
    ) -> Result<RestoreOutcome, AdminError> {
        self.restore_as(store, snapshot, None, flags, wait).await
    }

    /// `admin restore --undo <restore id>`: a restore to the snapshot the store's last
    /// restore left behind, named as its undo. Refused unless that restore is the store's
    /// last, finished, and its snapshot is still there. Returns that snapshot too.
    pub async fn undo_restore(
        &self,
        store: StoreId,
        restore: Uuid,
        flags: RestoreFlags,
        wait: Duration,
    ) -> Result<(SnapshotName, RestoreOutcome), AdminError> {
        let record = self.record(store).await?;
        let before = record
            .last_restore
            .as_ref()
            .filter(|l| l.id == restore && l.state == RestoreState::Done)
            .and_then(|l| l.before)
            .and_then(Newest::name)
            .ok_or_else(|| AdminError::Refused(RESTORE_NOT_AN_UNDO.to_owned()))?;
        let outcome = self
            .restore_as(store, before, Some(restore), flags, wait)
            .await?;
        Ok((before, outcome))
    }

    /// `admin restore --at <time>`: the newest snapshot at or before `at` that thinning
    /// keeps, by the bucket's time of each.
    pub async fn pick_at(
        &self,
        store: StoreId,
        at: Timestamp,
        retention_days: u32,
    ) -> Result<SnapshotName, AdminError> {
        let record = self.record(store).await?;
        let labelled = labelled(
            &*self.storage,
            &record,
            retention_days,
            Timestamp::from_millis(self.now()),
        )
        .await?;
        let files: Vec<_> = labelled
            .iter()
            .map(|(o, _)| SnapshotFile {
                name: o.name,
                prev: o.prev,
            })
            .collect();
        let floor = record.floor_at(self.now()).and_then(Newest::name);
        let points: Vec<_> = labelled
            .into_iter()
            .filter(|(o, label)| {
                label.is_some()
                    && path(&files, o.name).is_some_and(|chain| {
                        floor.is_none_or(|f| chain[0].name >= f)
                            && !record.snapshot_path_rejected(chain.iter().map(|file| file.name))
                    })
                    && !record.snapshot_removed(o.name.into(), self.now())
            })
            .map(|(o, _)| o)
            .collect();
        if let Some(o) = points
            .iter()
            .filter(|o| o.last_modified <= at)
            .max_by_key(|o| (o.last_modified, o.name))
        {
            return Ok(o.name);
        }
        Err(AdminError::Refused(
            match points
                .iter()
                .map(|o| o.last_modified)
                .min()
                .and_then(Timestamp::to_rfc3339)
            {
                Some(t) => format!("the oldest snapshot of the store {store} is from {t}"),
                None => format!("the store {store} has no snapshot yet"),
            },
        ))
    }

    /// A restore of `snapshot` as a server operator (`Actor::Operator`, not held to the
    /// store's restore rate), the undo of `undoes` when set.
    async fn restore_as(
        &self,
        store: StoreId,
        snapshot: SnapshotName,
        undoes: Option<Uuid>,
        flags: RestoreFlags,
        wait: Duration,
    ) -> Result<RestoreOutcome, AdminError> {
        let record = self.record(store).await?;
        let prefix = names::snapshot_prefix(store);
        let listing: Vec<_> = self
            .storage
            .list(&prefix)
            .await?
            .iter()
            .filter_map(|o| names::name_in(&prefix, &o.key))
            .collect();
        let Some(chain) = path(&listing, snapshot) else {
            return Err(AdminError::Refused(format!(
                "the store {store} has no snapshot {snapshot}"
            )));
        };
        let now = self.now();
        let base = Newest::from(chain[0].name);
        let ask = RestoreAsk {
            id: Uuid::now_v7(),
            target: Newest::from(snapshot),
            by: Actor::Operator,
            person: true,
            undo_forgets: flags.undo_forgets,
            below_floor: flags.below_floor,
            undoes,
            scope_restore: None,
        };
        let detail = json!({ "restore": ask.id, "snapshot": snapshot.to_string() });
        let started = |_: &StoreRecord, new: &StoreRecord| {
            let action = if undoes.is_some() {
                AppAction::RestoreUndone
            } else {
                AppAction::RestoreStarted
            };
            let mut events = vec![self.admin_event(action, &detail)];
            if flags.undo_forgets && new.holds_forgotten(ask.target) {
                events.push(self.admin_event(AppAction::ForgetUndone, &detail));
            }
            events
        };
        self.update_noted(
            record.user_id,
            store,
            |r| {
                if r.snapshot_path_rejected(chain.iter().map(|file| file.name)) {
                    return Err(AdminError::Refused(format!(
                        "the store {store} has no snapshot {snapshot}"
                    )));
                }
                restore_checks(r, &ask, now)?;
                if ask.below_floor && ask.undo_forgets {
                    r.lower_floor(base, now);
                } else if r.floor_at(now).is_some_and(|floor| base < floor) {
                    return Err(AdminError::Refused(RESTORE_BELOW_FLOOR.to_owned()));
                }
                Ok(())
            },
            started,
        )
        .await?;
        let targets = self.park_for_restore(&record).await?;
        let leases = Leases::new(self.db.clone());
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let mut parked = true;
            for &(slot, generation) in &targets {
                let done = leases.get(slot).await?.is_none_or(|l| {
                    l.value.state == LeaseState::Parked
                        || generation.is_some_and(|g| l.value.generation != g)
                });
                parked &= done;
            }
            if parked {
                return Ok(RestoreOutcome::Parked);
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(RestoreOutcome::Waiting);
            }
            tokio::time::sleep(Duration::from_secs(1).min(wait)).await;
        }
    }

    /// Asks the container that serves the store to park for a restore, and, in the middle
    /// of a slot change, the one that still holds it. Returns those slots, each with the
    /// holder's generation where its park is done once the lease has moved on.
    async fn park_for_restore(
        &self,
        record: &StoreRecord,
    ) -> Result<Vec<(Slot, Option<u64>)>, AdminError> {
        let leases = Leases::new(self.db.clone());
        let mut targets: Vec<(Slot, Option<u64>)> = vec![(record.slot(), None)];
        if let Some(holder) = record.holder
            && holder.slot != record.slot()
            && let Some(lease) = leases.get(holder.slot).await?
            && lease.value.state != LeaseState::Parked
            && lease.value.generation == holder.generation
        {
            targets.push((holder.slot, Some(holder.generation)));
        }
        for &(slot, _) in &targets {
            for _ in 0..5 {
                let Some(read) = leases.get(slot).await? else {
                    break;
                };
                if read.value.state == LeaseState::Parked {
                    break;
                }
                let mut next = read.value.clone();
                if !next.request_park(ParkReason::Restore, self.now()) {
                    break;
                }
                match leases.put(slot, &next, read.cond()).await {
                    Ok(()) => break,
                    Err(StateError::Conflict) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(targets)
    }

    /// `admin restore --store <id> --cancel`: clears the restore and asks the container
    /// that serves the store to park, so a restore it already loaded is not committed, and
    /// what it uploaded for it is never loaded. Every scheduled purge stays. A range this
    /// pushes out gets its time from the router's next open, not from this machine's clock.
    pub async fn cancel_restore(&self, store: StoreId) -> Result<(), AdminError> {
        let record = self.record(store).await?;
        let cancelled = |old: &StoreRecord, _: &StoreRecord| {
            if old.restore.is_none() {
                return Vec::new();
            }
            let restore = old.last_restore.as_ref().map(|l| l.id);
            vec![self.admin_event(AppAction::RestoreCancelled, &json!({ "restore": restore }))]
        };
        self.update_noted(
            record.user_id,
            store,
            |r| {
                r.cancel_restore(None);
                Ok(())
            },
            cancelled,
        )
        .await?;
        self.park_for_restore(&record).await?;
        Ok(())
    }

    /// `admin retire-before`: sets or clears the rollout record's `retire_before_ms`
    /// (the leader then parks the older containers in batches) and returns how many
    /// leases are still active. `clear` also lets the routers launch again after
    /// [`Self::stop_launches`]. Before any router has written the record, `clear` has
    /// nothing to clear and writes nothing; a time is refused.
    pub async fn retire_before(&self, at: RetireBefore) -> Result<usize, AdminError> {
        let value = match at {
            RetireBefore::Now => Some(self.now()),
            RetireBefore::At(t) => Some(t.millis()),
            RetireBefore::Clear => None,
        };
        let set = set_rollout(&Meta::new(self.db.clone()), |r| {
            r.retire_before_ms = value;
            if value.is_none() {
                r.launches_stopped = false;
            }
        })
        .await?;
        if !set && value.is_some() {
            return Err(no_router());
        }
        let leases = Leases::new(self.db.clone());
        let mut count = 0;
        let mut after = None;
        loop {
            let page = leases.list_active(100, after).await?;
            count += page.len();
            match page.last() {
                Some(last) if page.len() == 100 => after = Some(*last),
                _ => return Ok(count),
            }
        }
    }

    /// `admin retire-before --stop-all`, before its wait: sets the rollout record's
    /// `launches_stopped`, so that no router launches a user container (the pool fills
    /// nothing, and a request that needs a new container is refused) until
    /// `retire-before clear`. Running containers still park and stop.
    pub async fn stop_launches(&self) -> Result<(), AdminError> {
        if !set_rollout(&Meta::new(self.db.clone()), |r| r.launches_stopped = true).await? {
            return Err(no_router());
        }
        Ok(())
    }

    /// `admin retire-before --wait`: looks every 2 s, for up to `wait`, until no container
    /// record that started before `before` is starting, ready or claimed (a parking
    /// container stays claimed until its park ends). Returns how many still are: 0 once
    /// none is. A look that cannot read the records is tried again at the next one; only
    /// a failed last look is an error.
    pub async fn wait_retired(
        &self,
        before: Timestamp,
        wait: Duration,
    ) -> Result<usize, AdminError> {
        let containers = Containers::new(self.db.clone());
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let looked = containers.list().await.map(|list| {
                list.iter()
                    .filter(|c| {
                        c.value.state != ContainerState::Gone
                            && c.value.started_ms < before.millis()
                    })
                    .count()
            });
            let now = tokio::time::Instant::now();
            match looked {
                Ok(n) if n == 0 || now >= deadline => return Ok(n),
                Err(e) if now >= deadline => return Err(e.into()),
                Err(e) => {
                    tracing::warn!(kind = "state", error = %e, "the container records cannot be read; trying again");
                }
                Ok(_) => {}
            }
            tokio::time::sleep(RETIRE_POLL.min(deadline - now)).await;
        }
    }

    /// `admin retire-before <at> [--wait] [--stop-all]`, in its order. With `pods`
    /// (`--stop-all`) it first stops router launches ([`Self::stop_launches`]), before the
    /// time and the wait, so that no router launches a container the stop would miss while
    /// users still park. Then it sets the time ([`Self::retire_before`]), waits for the
    /// older containers when `wait` is given and `at` is a time, and, whatever the wait
    /// found, stops every user container `pods` lists ([`stop_all`]).
    pub async fn retire_and_stop(
        &self,
        at: RetireBefore,
        wait: Option<Duration>,
        pods: Option<&dyn Launcher>,
    ) -> Result<Retired, AdminError> {
        if pods.is_some() {
            self.stop_launches().await?;
        }
        let active = self.retire_before(at).await?;
        let running = match (wait, at) {
            (Some(wait), RetireBefore::At(t)) => Some(self.wait_retired(t, wait).await),
            _ => None,
        };
        let stopped = match pods {
            Some(pods) => Some(stop_all(pods, STOP_ALL_WAIT).await),
            None => None,
        };
        Ok(Retired {
            active,
            running,
            stopped,
        })
    }

    /// `admin snapshots --store <id>`: [`snapshot_list`].
    pub async fn snapshots(
        &self,
        store: StoreId,
        retention_days: u32,
    ) -> Result<Value, AdminError> {
        let record = self.record(store).await?;
        Ok(snapshot_list(
            &*self.storage,
            &record,
            retention_days,
            Timestamp::from_millis(self.now()),
        )
        .await?)
    }
}

/// What [`Admin::retire_and_stop`] did.
#[derive(Debug)]
pub struct Retired {
    /// The leases still active.
    pub active: usize,
    /// `--wait`: the older containers still running at the end, or the last look's error.
    pub running: Option<Result<usize, AdminError>>,
    /// `--stop-all`.
    pub stopped: Option<StopAll>,
}

/// What `retire-before --stop-all` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopAll {
    /// The user containers it stopped.
    pub stopped: usize,
    /// How many the launcher still listed at the last look: 0 once they are all gone,
    /// `None` when the launcher could not be reached then.
    pub left: Option<usize>,
}

/// `admin retire-before --stop-all`: stops every user container `launcher` lists, and one
/// listed later too, and looks every 2 s until it lists none, for up to `wait`. A stop is
/// the launcher's graceful one, so a container that holds data parks and saves first.
pub async fn stop_all(launcher: &dyn Launcher, wait: Duration) -> StopAll {
    let deadline = tokio::time::Instant::now() + wait;
    let mut stopped = std::collections::HashSet::<LaunchHandle>::new();
    loop {
        let left = match launcher.list().await {
            Ok(listed) => {
                for c in &listed {
                    if !stopped.contains(&c.handle) {
                        match launcher.stop(&c.handle, "retire_before").await {
                            Ok(()) => {
                                stopped.insert(c.handle.clone());
                            }
                            Err(e) => {
                                tracing::warn!(kind = "stop", handle = %c.handle.0, error = %e, "a user container was not stopped yet");
                            }
                        }
                    }
                }
                Some(listed.len())
            }
            Err(e) => {
                tracing::warn!(kind = "launcher", error = %e, "the launcher cannot be reached");
                None
            }
        };
        let now = tokio::time::Instant::now();
        if left == Some(0) || now >= deadline {
            return StopAll {
                stopped: stopped.len(),
                left,
            };
        }
        tokio::time::sleep(RETIRE_POLL.min(deadline - now)).await;
    }
}

/// `admin retire-before clear` before any router has written the rollout record: nothing
/// to clear. It only reads, so the command can ask it before it reads the field key, which
/// on an empty database would be made.
pub async fn nothing_to_clear(db: Arc<dyn StateDb>) -> Result<bool, AdminError> {
    Ok(Meta::new(db).rollout().await?.is_none())
}

/// The refusal of a rollout record change before any router has written the record.
fn no_router() -> AdminError {
    AdminError::Refused("no router has started against this database yet".into())
}

/// Changes the rollout record with `change`; `false` when no router has written the
/// record yet.
async fn set_rollout(meta: &Meta, change: impl Fn(&mut Rollout)) -> Result<bool, AdminError> {
    for _ in 0..5 {
        let Some(read) = meta.rollout().await? else {
            return Ok(false);
        };
        let mut next = read.value.clone();
        change(&mut next);
        match meta.put_rollout(&next, read.cond()).await {
            Ok(()) => return Ok(true),
            Err(StateError::Conflict) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(StateError::Unavailable("the rollout record kept changing".into()).into())
}

/// The checks of an operator's restore, run inside the record update that writes it
/// (`StoreRecord::begin_restore`, by `Actor::Operator`, which the store's restore rate does
/// not hold back): the store is marked deleted, a restore already waits, an undo that is not
/// the undo of the store's last restore, the target is a copy a ninth cancelled restore
/// pushed out, the target is below the floor (except with `below_floor` and `undo_forgets`
/// together, which lower the floor to it), or it brings forgotten memories back without
/// `undo_forgets`: refused. Else the restore is written.
pub fn restore_checks(
    r: &mut StoreRecord,
    ask: &RestoreAsk,
    now_ms: i64,
) -> Result<(), AdminError> {
    if r.snapshot_removed(ask.target, now_ms) {
        return Err(AdminError::Refused("That snapshot was removed.".into()));
    }
    r.begin_restore(ask, now_ms).map_err(|why| {
        AdminError::Refused(
            match why {
                BeginRefused::Deleted => RESTORE_DELETED,
                BeginRefused::NotAnUndo => RESTORE_NOT_AN_UNDO,
                // An operator is a person, and not held to the rate: neither happens.
                BeginRefused::PersonNeeded => RESTORE_UNDOES_FORGETS,
                BeginRefused::RateLimited { .. } => "The store was restored too often just now.",
                BeginRefused::Refused(RestoreRefused::Waiting) => RESTORE_WAITING,
                BeginRefused::Refused(RestoreRefused::BelowFloor) => RESTORE_BELOW_FLOOR,
                BeginRefused::Refused(RestoreRefused::Evicted) => RESTORE_EVICTED,
                BeginRefused::Refused(RestoreRefused::UndoesForgets) => RESTORE_UNDOES_FORGETS,
            }
            .to_owned(),
        )
    })
}

/// A store's snapshot files as the bucket lists them, newest first, each with the label
/// `thin` gives it under the record at `now`.
async fn labelled(
    storage: &dyn ObjectStorage,
    record: &StoreRecord,
    retention_days: u32,
    now: Timestamp,
) -> Result<Vec<(SnapshotObject, Option<RetainedBecause>)>, StorageError> {
    let prefix = names::snapshot_prefix(record.id);
    let mut objects: Vec<SnapshotObject> = storage
        .list(&prefix)
        .await?
        .iter()
        .filter_map(|o| names::listed(&prefix, o))
        .collect();
    objects.sort_by_key(|o| std::cmp::Reverse(o.name));
    let labels = record.thin_snapshots(&objects, retention_days, now);
    Ok(objects.into_iter().zip(labels).collect())
}

/// A store's snapshots, newest first, each with its object key (`path`), how it is stored
/// (`storage`, and `prev`, the file it is built on), the label `thin` gives it
/// (`retainedBecause`), when it will be removed and why (`removeAt`, `removeBecause`), and
/// whether it is from before the newest forget (`holdsForgotten`): the body of
/// `knoggin admin snapshots`. Worked out from the record and one listing.
pub async fn snapshot_list(
    storage: &dyn ObjectStorage,
    record: &StoreRecord,
    retention_days: u32,
    now: Timestamp,
) -> Result<Value, StorageError> {
    let now_ms = now.millis();
    let labelled = labelled(storage, record, retention_days, now).await?;
    let files: Vec<_> = labelled
        .iter()
        .map(|(o, _)| SnapshotFile {
            name: o.name,
            prev: o.prev,
        })
        .collect();
    let items: Vec<Value> = labelled.into_iter()
        .map(|(o, retained)| {
            let name = Newest::from(o.name);
            let chain = path(&files, o.name);
            let refused = record.snapshot_path_rejected([o.name])
                || chain.as_ref().is_some_and(|files| {
                    record.snapshot_path_rejected(files.iter().map(|file| file.name))
                });
            // Below a due floor it goes at the next lifecycle pass; below a forget that is
            // not due, when that purge falls due. The highest name never goes. An upload of
            // an abandoned restore counts as that restore's target.
            let remove_at = if refused {
                Some(now_ms)
            } else if retained == Some(RetainedBecause::Newest) {
                None
            } else {
                record.remove_at(name, now_ms)
            };
            json!({
                "name": o.name.to_string(),
                "generation": o.name.generation(),
                "sequence": o.name.sequence(),
                "path": names::file_key(record.id, SnapshotFile { name: o.name, prev: o.prev }),
                "chain": chain.map(|files| {
                    files.into_iter().map(|file| names::file_key(record.id, file)).collect::<Vec<_>>()
                }),
                "storage": if o.prev.is_some() { "changes" } else { "full" },
                "prev": o.prev.map(|p| p.to_string()),
                "sizeBytes": o.size_bytes,
                "lastModified": o.last_modified.to_rfc3339(),
                "retainedBecause": retained,
                "removeAt": remove_at.and_then(|t| Timestamp::from_millis(t).to_rfc3339()),
                "removeBecause": remove_at.map(|_| if refused { "commit_refused" } else { "forget" }),
                "holdsForgotten": record.holds_forgotten(name),
            })
        })
        .collect();
    Ok(json!({ "items": items }))
}

/// How a key rotation reaches the key that seals the state database's items: on one host
/// the state key set file, on AWS the state key record. The binary has one for each.
#[async_trait]
pub trait ItemKey: Send + Sync {
    /// The database. In re-seal mode reads try the current item key and those the database
    /// vouches for (the one its schema record opens under, and those a stopped rotation's
    /// marker names), and writes use the current one; otherwise only the current one opens
    /// anything. Re-seal mode refuses a database that holds items but no schema record, and
    /// keys that lack the one its schema record opens under.
    async fn open(
        &self,
        keys: &dyn KeyProvider,
        reseal: bool,
    ) -> Result<Arc<dyn StateDb>, AdminError>;
    /// A new item key becomes the current one; the one before still opens items in re-seal
    /// mode. Run again after a run that stopped, it adds at most a key that nothing uses.
    async fn replace(&self, keys: &dyn KeyProvider) -> Result<(), AdminError>;
    /// Only the current item key is kept where it can be. Returns the IDs of the other keys
    /// still there, which nothing uses any more: those of a key set file that cannot be
    /// written (`finish_key_set`), none in the database.
    async fn finish(&self, keys: &dyn KeyProvider) -> Result<Vec<String>, AdminError>;
    /// Whether the item key is a key set file (one host), which `--prepared` takes as it is.
    /// Otherwise it is in the database, and the rotation replaces it there (AWS).
    fn in_file(&self) -> bool;
}

/// Where a rotation's master key lives.
#[derive(Debug, Clone)]
pub enum MasterKey<'a> {
    /// A key set file: a new key becomes its current one.
    File(&'a Path),
    /// A key service that rotates its own key material (KMS).
    Service(Arc<dyn KeyProvider>),
}

/// What `admin rotate-master-key` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rotated {
    /// The master key that wraps the new field key.
    pub kek_id: String,
    /// What the walk did.
    pub walk: reseal::Report,
    /// The IDs of the keys left in the state key set file besides its current one, which
    /// nothing uses any more: the file could not be written. They may be removed from it
    /// now, and must be when the rotation was for a leaked key.
    pub removable_state_keys: Vec<String>,
    /// This run finished a rotation that an earlier run started and made the keys of; it
    /// made no key itself.
    pub finished_earlier: bool,
    /// Snapshots written before the rotation stay readable with the old key until they
    /// expire, about this time.
    pub older_snapshots_readable_until: Timestamp,
}

/// Step 1 of a rotation refuses while any lease is active.
pub const CONTAINERS_RUN: &str = "containers are still running: run \"knoggin admin \
     retire-before now\", wait for 0 active leases, then stop the routers";

/// `--prepared` without new keys in the files.
pub const NOT_PREPARED: &str = "--prepared: a key file does not hold its new key, and no \
     rotation is unfinished; run \"knoggin admin rotate-master-key --prepare\" where the key \
     files can be written, and put every new file in place first";

/// Why a key set file that cannot be written stops a rotation, and the way round it.
pub fn cannot_write(path: &Path, e: &SourceError) -> AdminError {
    AdminError::Refused(format!(
        "{} cannot be written ({e}); where the key files are a read-only mount, run \
         \"knoggin admin rotate-master-key --prepare\" where they can be written, put the new \
         files in place, then run \"knoggin admin rotate-master-key --prepared\"",
        path.display()
    ))
}

/// Replaces a key set file: a temporary file, synced and renamed over the old one, mode
/// 0444 like the other secret files.
pub fn replace_key_set(path: &Path, set: &MasterKeySet) -> Result<(), SourceError> {
    replace_key_file(path, set)?;
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o444))
        .map_err(SourceError::Io)
}

/// The end of a rotation of a state key set file: only its current key is kept, where the
/// file can be written. Returns the IDs of the keys left in it besides the current one,
/// which nothing uses any more: none, or every key before when it cannot be written.
pub fn finish_key_set(path: &Path, mut set: MasterKeySet) -> Vec<String> {
    let others = set.other_kek_ids();
    set.keep_only_current();
    match replace_key_set(path, &set) {
        Ok(()) => Vec::new(),
        Err(_) => others,
    }
}

/// Runs key file work on the blocking pool.
async fn key_file<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, AdminError> + Send + 'static,
) -> Result<T, AdminError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| AdminError::Keys("the key file task stopped".into()))?
}

fn read_set(path: &Path) -> Result<MasterKeySet, AdminError> {
    read_key_file(path, FileRule::NotWritableByOthers)
        .map_err(|e| AdminError::Keys(format!("{}: {e}", path.display())))
}

/// `admin rotate-master-key`, with the routers and the lifecycle task stopped: replaces
/// the master key (file providers), the key that seals the state database's items and the
/// field key, then seals every record again and ends every session.
///
/// 1. Refuses while a lease is active, and when the database holds items but no schema
///    record: nothing then says which item key it is under.
/// 2. A rotation that did not finish (the field key record holds the key before) goes on
///    at step 6 with the keys it made.
/// 3. A key set file gets a new current master key, saved before anything else; the old
///    ones stay, because old snapshot headers name them.
/// 4. A new item key becomes current.
/// 5. The rotation marker gets the current item key, under the key the database is still
///    under, so that a run again after a stop (also with another current item key, after
///    another `--prepare`) still reads what this one wrote. Then a new field key, wrapped
///    under the current master key, with the old one beside it.
/// 6. The walk.
/// 7. The schema record and the field key record are written again and the marker is
///    emptied, the old item key is dropped (a key set file that cannot be written keeps
///    the old keys, and `Rotated` lists them), and last the field key record forgets the
///    old field key. Until then the routers refuse to start.
/// 8. Every container is retired.
///
/// With `prepared` the key files are used as they are (after `prepare_rotation`): the
/// command refuses unless each of them holds a new current key or a rotation is
/// unfinished. An item key in the database (AWS) is still replaced here. Each step can be
/// repeated: a run that stopped is run again.
pub async fn rotate_master_key(
    item_key: &dyn ItemKey,
    master: MasterKey<'_>,
    prepared: bool,
    clock: Clock,
    retention_days: u32,
) -> Result<Rotated, AdminError> {
    // The current key of a master key set file.
    let mut master_kek = None;
    let mut keys: Arc<dyn KeyProvider> = match &master {
        MasterKey::File(path) => {
            let path = path.to_path_buf();
            let set = key_file(move || read_set(&path)).await?;
            master_kek = Some(set.current_kek_id());
            Arc::new(LocalKeyProvider::new(set))
        }
        MasterKey::Service(keys) => keys.clone(),
    };
    let mut db = item_key.open(&*keys, true).await?;
    if !Leases::new(db.clone())
        .list_active(1, None)
        .await?
        .is_empty()
    {
        return Err(AdminError::Refused(CONTAINERS_RUN.into()));
    }
    reseal::check_schema(&*db).await?;
    let unfinished = Meta::new(db.clone()).rotation_unfinished().await?;
    if !unfinished {
        if prepared {
            prepared_keys_are_new(item_key, &*keys, &db, master_kek.as_deref()).await?;
        } else if let MasterKey::File(path) = &master {
            let path = path.to_path_buf();
            let set = key_file(move || {
                let mut set = read_set(&path)?;
                set.rotate().map_err(|e| AdminError::Keys(e.to_string()))?;
                replace_key_set(&path, &set).map_err(|e| cannot_write(&path, &e))?;
                Ok(set)
            })
            .await?;
            keys = Arc::new(LocalKeyProvider::new(set));
        }
        // A prepared key file holds the new state key already; a table's is made here.
        if !prepared || !item_key.in_file() {
            item_key.replace(&*keys).await?;
            db = item_key.open(&*keys, true).await?;
        }
    }
    let meta = Meta::new(db.clone());
    db.mark_rotation().await?;
    let field = meta.replace_field_key(&*keys).await?;
    let walk = reseal::run(&*db, &field.old, &field.new).await?;
    // The schema record first: while the field key record still holds the old key, the
    // routers refuse to start whatever happens after it.
    meta.reseal_schema().await?;
    let removable_state_keys = item_key.finish(&*keys).await?;
    meta.end_field_key_rotation().await?;
    let now = clock();
    set_rollout(&meta, |r| r.retire_before_ms = Some(now)).await?;
    let days = i64::from(retention_days).saturating_mul(MILLIS_PER_DAY);
    Ok(Rotated {
        kek_id: field.kek_id,
        walk,
        removable_state_keys,
        finished_earlier: unfinished,
        older_snapshots_readable_until: Timestamp::from_millis(now.saturating_add(days)),
    })
}

/// `--prepared` takes the key files as they are, so each must hold a new current key, one
/// that seals nothing yet: the master key wraps no field key, and the state key does not
/// open the schema record. Refuses when there is no key file at all.
async fn prepared_keys_are_new(
    item_key: &dyn ItemKey,
    keys: &dyn KeyProvider,
    db: &Arc<dyn StateDb>,
    master_kek: Option<&str>,
) -> Result<(), AdminError> {
    let not_prepared = || Err(AdminError::Refused(NOT_PREPARED.into()));
    if master_kek.is_none() && !item_key.in_file() {
        return not_prepared();
    }
    if master_kek.is_some()
        && Meta::new(db.clone()).field_key_kek_id().await?.as_deref() == master_kek
    {
        return not_prepared();
    }
    if item_key.in_file() {
        match Meta::new(item_key.open(keys, false).await?)
            .schema_opens()
            .await
        {
            Err(StateError::Corrupt(_)) => {}
            Ok(()) => return not_prepared(),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// What `admin rotate-master-key --prepare` wrote: the new current keys' IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// The new master key, when the master key is a key set file.
    pub master_kek_id: Option<String>,
    /// The new state key, on one host.
    pub state_key_id: Option<String>,
}

/// `admin rotate-master-key --prepare`, where the key files can be written. It touches no
/// database and removes no key: the master key set gets a new current key first, then the
/// state key set. A key set keeps the keys before, which open nothing: a rotation reads
/// only with the current state key, the one the database is still under and those a
/// stopped run of it sealed records under, so running this twice before `--prepared`, or
/// again after a `--prepared` that stopped, is safe. A master key file that cannot be
/// written leaves the state key file as it was. `--prepared` then rotates with the files
/// as they are.
pub async fn prepare_rotation(
    master_key_file: Option<&Path>,
    state_key_file: Option<&Path>,
) -> Result<Prepared, AdminError> {
    let add = |path: Option<&Path>| {
        let path = path.map(Path::to_path_buf);
        key_file(move || {
            let Some(path) = path else {
                return Ok(None);
            };
            let mut set = read_set(&path)?;
            set.rotate().map_err(|e| AdminError::Keys(e.to_string()))?;
            replace_key_set(&path, &set)
                .map_err(|e| AdminError::Keys(format!("{}: {e}", path.display())))?;
            Ok(Some(set.current_kek_id()))
        })
    };
    let master_kek_id = add(master_key_file).await?;
    let state_key_id = add(state_key_file).await?;
    Ok(Prepared {
        master_kek_id,
        state_key_id,
    })
}

/// One of the six checks of the bucket self-test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BucketStep {
    /// 1. A signed create-only upload succeeds.
    Upload,
    /// 2. The same upload again is refused with 412.
    CreateOnly,
    /// 3. Without `If-None-Match`, with another `Content-Length`, or without its
    ///    signature, the upload is refused.
    Signed,
    /// 4. A link signed 10 seconds ago with a 1-second lifetime is refused.
    Expiry,
    /// 5. A listing shows the object with the right size at once.
    Listing,
    /// 6. The router's own credentials cannot delete the object of step 1.
    NoDelete,
}

impl BucketStep {
    /// The check's name, as `admin selftest` prints it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::CreateOnly => "create_only",
            Self::Signed => "signed",
            Self::Expiry => "expiry",
            Self::Listing => "listing",
            Self::NoDelete => "no_delete",
        }
    }
}

/// A bucket check that failed, and why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("bucket check {} failed: {reason}", step.as_str())]
pub struct BucketFailure {
    /// Which check.
    pub step: BucketStep,
    /// Why, without any address or credential.
    pub reason: String,
}

const SELFTEST_BODY: &[u8] = b"knoggin bucket self-test\n";

/// The six bucket checks, with objects under `selftest/`. `http` sends the signed
/// requests (no redirects); `now` is the signing time. With `router_may_delete`
/// (`storage.router_may_delete`) the delete check only logs a warning. The router runs this
/// at start and refuses to start if it fails; `admin selftest` runs it too.
pub async fn bucket_selftest(
    storage: &dyn ObjectStorage,
    http: &reqwest::Client,
    now: Timestamp,
    router_may_delete: bool,
) -> Result<(), BucketFailure> {
    let fail = |step: BucketStep, reason: String| BucketFailure { step, reason };
    let ttl = Duration::from_secs(60);
    let len = SELFTEST_BODY.len() as u64;
    let new_key = || format!("{}{}", names::SELFTEST, uuid::Uuid::now_v7());
    let key = new_key();
    let sign = |key: String, ttl: Duration, at: Timestamp| async move {
        storage.presign_put_new(&key, len, ttl, at).await
    };

    // 1.
    let link = sign(key.clone(), ttl, now)
        .await
        .map_err(|e| fail(BucketStep::Upload, e.to_string()))?;
    let status = send(http, &link, SELFTEST_BODY.to_vec(), Probe::AsSigned)
        .await
        .map_err(|e| fail(BucketStep::Upload, e))?;
    if !status.is_success() {
        return Err(fail(BucketStep::Upload, format!("the upload got {status}")));
    }
    // 2.
    let again = send(http, &link, SELFTEST_BODY.to_vec(), Probe::AsSigned)
        .await
        .map_err(|e| fail(BucketStep::CreateOnly, e))?;
    if again != reqwest::StatusCode::PRECONDITION_FAILED {
        return Err(fail(
            BucketStep::CreateOnly,
            format!("a second upload to the same name got {again}, not 412"),
        ));
    }
    // 3. On a fresh name, so that only the signature can refuse them.
    let fresh = sign(new_key(), ttl, now)
        .await
        .map_err(|e| fail(BucketStep::Signed, e.to_string()))?;
    for (probe, what) in [
        (Probe::WithoutIfNoneMatch, "without If-None-Match"),
        (Probe::LongerBody, "with another Content-Length"),
        (Probe::WithoutSignature, "without its signature"),
    ] {
        let status = send(http, &fresh, SELFTEST_BODY.to_vec(), probe)
            .await
            .map_err(|e| fail(BucketStep::Signed, e))?;
        if status.is_success() {
            return Err(fail(
                BucketStep::Signed,
                format!("an upload {what} was accepted"),
            ));
        }
    }
    // 4. Signed as of 10 seconds ago with a 1-second lifetime: no wait needed.
    let stale = sign(
        new_key(),
        Duration::from_secs(1),
        Timestamp::from_millis(now.millis().saturating_sub(10_000)),
    )
    .await
    .map_err(|e| fail(BucketStep::Expiry, e.to_string()))?;
    let status = send(http, &stale, SELFTEST_BODY.to_vec(), Probe::AsSigned)
        .await
        .map_err(|e| fail(BucketStep::Expiry, e))?;
    if status.is_success() {
        return Err(fail(
            BucketStep::Expiry,
            "an upload with an expired link was accepted".into(),
        ));
    }
    // 5.
    let listed = storage
        .list(names::SELFTEST)
        .await
        .map_err(|e| fail(BucketStep::Listing, e.to_string()))?;
    match listed.iter().find(|o| o.key == key) {
        Some(o) if o.size == len => {}
        Some(o) => {
            return Err(fail(
                BucketStep::Listing,
                format!("the listing gives {} bytes, not {len}", o.size),
            ));
        }
        None => {
            return Err(fail(
                BucketStep::Listing,
                "the listing does not show the new object".into(),
            ));
        }
    }
    // 6. Only the lifecycle task may delete; the router's key must not be able to.
    if router_may_delete {
        tracing::warn!(
            kind = "bucket",
            "storage.router_may_delete is set: the router's bucket key is not checked for delete rights"
        );
        return Ok(());
    }
    match storage.delete(std::slice::from_ref(&key)).await {
        // Only a refusal for want of rights proves anything: a bucket that refuses the call
        // for another reason (an unsupported request, say) may still delete one at a time.
        Err(StorageError::Refused(code)) if code == "AccessDenied" => Ok(()),
        Err(StorageError::Refused(code)) => Err(fail(
            BucketStep::NoDelete,
            format!(
                "the bucket refused the delete with {code}, not AccessDenied, so the check \
                 cannot tell whether the router's bucket key may delete objects; if this bucket cannot \
                 separate the rights, set storage.router_may_delete = true"
            ),
        )),
        Ok(()) => Err(fail(
            BucketStep::NoDelete,
            "the router's bucket key may delete objects: give it read, list and create-only \
             upload, and nothing else"
                .into(),
        )),
        Err(e) => Err(fail(BucketStep::NoDelete, e.to_string())),
    }
}

/// How a self-test upload departs from its signed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    AsSigned,
    WithoutIfNoneMatch,
    LongerBody,
    WithoutSignature,
}

/// Sends `link` with `body`; the status. Errors name no address: a link is a secret.
async fn send(
    http: &reqwest::Client,
    link: &SignedRequest,
    mut body: Vec<u8>,
    probe: Probe,
) -> Result<reqwest::StatusCode, String> {
    let mut url = link.url.clone();
    if probe == Probe::WithoutSignature {
        let (base, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
        let kept: Vec<&str> = query
            .split('&')
            .filter(|p| !p.starts_with("X-Amz-Signature="))
            .collect();
        url = format!("{base}?{}", kept.join("&"));
    }
    let method = reqwest::Method::from_bytes(link.method.as_bytes())
        .map_err(|_| "a bad method".to_owned())?;
    let mut req = http.request(method, url);
    for (name, value) in &link.headers {
        let lower = name.to_ascii_lowercase();
        if lower == "content-length"
            || (probe == Probe::WithoutIfNoneMatch && lower == "if-none-match")
        {
            continue;
        }
        req = req.header(name.as_str(), value.as_str());
    }
    if probe == Probe::LongerBody {
        body.push(b'x');
    }
    let answer = tokio::time::timeout(Duration::from_secs(30), req.body(body).send())
        .await
        .map_err(|_| "the bucket did not answer in time".to_owned())?
        .map_err(|e| format!("the bucket cannot be reached ({})", e.without_url()))?;
    Ok(answer.status())
}

/// What `admin selftest` found: each part `Ok` or why it failed.
#[derive(Debug)]
pub struct SelftestReport {
    /// One read of the state database.
    pub database: Result<(), String>,
    /// A data key made under the nil store ID and unwrapped again.
    pub key_provider: Result<(), String>,
    /// The six bucket checks.
    pub bucket: Result<(), BucketFailure>,
}

impl SelftestReport {
    /// Whether every part passed.
    pub fn passed(&self) -> bool {
        self.database.is_ok() && self.key_provider.is_ok() && self.bucket.is_ok()
    }
}

/// `admin selftest`: the state database, the key provider and the bucket.
/// `router_may_delete` is `storage.router_may_delete`.
pub async fn selftest(
    db: Arc<dyn StateDb>,
    keys: &dyn KeyProvider,
    storage: &dyn ObjectStorage,
    http: &reqwest::Client,
    now: Timestamp,
    router_may_delete: bool,
    initialized_only: bool,
) -> SelftestReport {
    let meta = Meta::new(db);
    let database = if initialized_only {
        meta.require_initialized().await
    } else {
        meta.check_schema().await
    }
    .map_err(|e| e.to_string());
    let key_provider = if initialized_only {
        match &database {
            Ok(()) => meta
                .initialized_field_keys(keys)
                .await
                .map(drop)
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.clone()),
        }
    } else {
        async {
            let (key, wrapped) = keys
                .generate(knoggin_crypto::KeyScope::STATE)
                .await
                .map_err(|e| e.to_string())?;
            let back = keys
                .unwrap(knoggin_crypto::KeyScope::STATE, &wrapped)
                .await
                .map_err(|e| e.to_string())?;
            if knoggin_crypto::token::eq(key.expose(), back.expose()) {
                Ok(())
            } else {
                Err("the key did not unwrap to itself".to_owned())
            }
        }
        .await
    };
    let bucket = bucket_selftest(storage, http, now, router_may_delete).await;
    SelftestReport {
        database,
        key_provider,
        bucket,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_names_are_padded() {
        assert_eq!(
            parse_snapshot("12-3").unwrap().to_string(),
            "0000000012-0000000003"
        );
        assert_eq!(
            parse_snapshot("0000000012-0000000003").unwrap(),
            SnapshotName::new(12, 3).unwrap()
        );
        for bad in ["12", "-3", "12-", "a-1", "1-2-3", "12345678901-1", "1 -2"] {
            assert!(parse_snapshot(bad).is_err(), "{bad}");
        }
        assert!(parse_snapshot("9999999999-1").is_ok());
    }

    #[test]
    fn retire_before_takes_now_clear_or_a_time() {
        assert_eq!("now".parse::<RetireBefore>().unwrap(), RetireBefore::Now);
        assert_eq!(
            "clear".parse::<RetireBefore>().unwrap(),
            RetireBefore::Clear
        );
        assert!(matches!(
            "2026-11-23T10:00:00Z".parse::<RetireBefore>().unwrap(),
            RetireBefore::At(_)
        ));
        assert!("yesterday".parse::<RetireBefore>().is_err());
    }
}
